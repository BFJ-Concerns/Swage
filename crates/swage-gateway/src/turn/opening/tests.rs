//! What each turn of a conversation opens with, as the provider is sent it,
//! when something it was told has changed since the turn before.

use std::path::Path;
use std::sync::Arc;

use swage_core::{ChatMessage, CompletionRequest, FinishReason, Role, StreamChunk, ToolReplayPart};
use swage_storage::store::{
    MaterialStore, SkillActivationStore, ThreadStore, TopicStore, TurnStore,
    WorkspaceAttachmentStore,
};
use swage_storage::{AttachmentScopeKind, MaterialSourceKind, NewMaterial, NewWorkspaceAttachment};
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

    async fn store_secret(&self, value: &str) {
        self.state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Release token".into(),
                material_kind: "plugin_secret".into(),
                owner_kind: "service".into(),
                backend_kind: "managed".into(),
                scope_kind: "plugin".into(),
                scope_id: Some("release".into()),
                metadata: None,
                value: Some(value.into()),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .unwrap();
    }

    /// Have the openings so far list a tool as another version of Swage
    /// described it, so that the next turn opens afresh.
    async fn upgrade(&self) {
        let mut db = self.storage.db.lock().await;
        for record in db.turn_openings.values_mut() {
            if let Some(opening) = &mut record.opening {
                opening["tools"]["echo"] = "as it was before".into();
            }
        }
    }

    async fn opened_for(&self) -> Vec<serde_json::Value> {
        let accounts = self.accounts().await;
        accounts
            .iter()
            .map(|account| account["opened_for"].clone())
            .collect()
    }

    /// Attach a folder to the conversation's topic as one the person trusts,
    /// with `guidance` as its `AGENTS.md`.
    async fn attach_folder(&self, guidance: &str) -> (tempfile::TempDir, Uuid) {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("AGENTS.md"), guidance).unwrap();
        let topic = TopicStore::general_scope(&*self.storage).await.unwrap();
        let attachment = self
            .storage
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id: topic.id,
                label: "Project".into(),
                path: folder
                    .path()
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                permissions: vec!["read".into(), "write".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        (folder, attachment.id)
    }

    async fn attach_reference(&self, title: &str, text: &str) -> Uuid {
        self.storage
            .create_material(NewMaterial {
                id: Uuid::new_v4(),
                scope_kind: AttachmentScopeKind::Session,
                session_id: Some(self.session_id),
                topic_id: None,
                source_kind: MaterialSourceKind::Manual,
                source_attachment_id: None,
                title: title.into(),
                relative_path: format!("{title}.md"),
                mime_type: "text/markdown".into(),
                content_text: text.into(),
            })
            .await
            .unwrap()
            .id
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

/// Whether a model is given `text` anywhere in `request`.
fn holds(request: &CompletionRequest, text: &str) -> bool {
    serde_json::to_string(&(&request.messages, &request.tool_definitions))
        .unwrap()
        .contains(text)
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

const TOKEN: &str = "tok-5f1e0c9a77";

#[tokio::test]
async fn a_value_stored_as_a_secret_is_out_of_the_next_request() {
    let conversation = Conversation::new(vec![says("One."), says("Two."), says("Three.")]).await;
    let guidance = conversation.root().join("AGENTS.md");
    std::fs::write(&guidance, format!("Release with {TOKEN}.")).unwrap();
    conversation.turn("First").await;
    conversation.store_secret(TOKEN).await;
    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    conversation.turn("Second").await;
    conversation.turn("Third").await;

    let requests = conversation.requests();
    assert!(holds(&requests[0], TOKEN));
    for request in &requests[1..] {
        assert!(!holds(request, TOKEN));
        assert!(system_text(request).contains("Release with the stored token."));
    }
    assert!(goes_on_from(&requests[2], &requests[1]));
    let accounts = conversation.accounts().await;
    assert_eq!(accounts[1]["opened_for"], "secret");
    assert_eq!(accounts[2]["first_sent_by"], accounts[1]["first_sent_by"]);
}

#[tokio::test]
async fn a_folder_no_longer_trusted_is_out_of_the_next_request() {
    let conversation = Conversation::new(vec![says("One."), says("Two."), says("Three.")]).await;
    let (folder, id) = conversation.attach_folder("Follow the project.").await;
    let path = folder.path().canonicalize().unwrap();
    conversation.turn("First").await;
    conversation
        .storage
        .set_workspace_trust(id, false)
        .await
        .unwrap();
    conversation.turn("Second").await;
    conversation.turn("Third").await;

    let requests = conversation.requests();
    assert!(system_text(&requests[0]).contains("Follow the project."));
    for request in &requests[1..] {
        assert!(!holds(request, "Follow the project."));
        assert!(!holds(request, path.to_str().unwrap()));
    }
    assert!(goes_on_from(&requests[2], &requests[1]));
    let accounts = conversation.accounts().await;
    assert_eq!(accounts[1]["opened_for"], "taken_away");
    assert_eq!(accounts[2]["first_sent_by"], accounts[1]["first_sent_by"]);
}

#[tokio::test]
async fn a_reference_archived_is_out_of_the_next_request() {
    let conversation = Conversation::new(vec![says("One."), says("Two.")]).await;
    let id = conversation
        .attach_reference("Launch plan", "Launch on Tuesday.")
        .await;
    conversation.turn("First").await;
    conversation.storage.archive_material(id).await.unwrap();
    conversation.turn("Second").await;

    let requests = conversation.requests();
    assert!(holds(&requests[0], "Launch on Tuesday."));
    assert!(!holds(&requests[1], "Launch on Tuesday."));
    assert!(!holds(&requests[1], "Launch plan"));
}

#[tokio::test]
async fn a_value_stored_as_a_secret_is_quoted_by_no_note_since() {
    let conversation =
        Conversation::new(["One.", "Two.", "Three.", "Four."].map(says).to_vec()).await;
    let guidance = conversation.root().join("AGENTS.md");
    conversation.turn("First").await;
    std::fs::write(&guidance, format!("Release with {TOKEN}.")).unwrap();
    conversation.turn("Second").await;
    conversation.store_secret(TOKEN).await;
    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    conversation.turn("Third").await;
    // Put back in the file, it is the file's to say and still no note's.
    std::fs::write(&guidance, format!("Release with {TOKEN}, please.")).unwrap();
    conversation.turn("Fourth").await;

    let requests = conversation.requests();
    assert!(last_words(&requests[1]).contains(TOKEN));
    assert!(!holds(&requests[2], TOKEN));
    assert!(!last_words(&requests[3]).contains(TOKEN));
    let accounts = conversation.accounts().await;
    assert_eq!(accounts[2]["opened_for"], "secret");
    assert_eq!(accounts[3]["opened_for"], "secret");
}

/// A store masks a secret in the record of an opening that held one, so the
/// record itself has to say that it did.
#[tokio::test]
async fn an_opening_that_held_a_secret_from_the_first_is_not_gone_on_from() {
    let conversation = Conversation::new(vec![says("One."), says("Two.")]).await;
    let guidance = conversation.root().join("AGENTS.md");
    conversation.store_secret(TOKEN).await;
    std::fs::write(&guidance, format!("Release with {TOKEN}.")).unwrap();
    conversation.turn("First").await;
    for record in conversation
        .storage
        .db
        .lock()
        .await
        .turn_openings
        .values_mut()
    {
        let mut opening = record.opening.take().unwrap().to_string();
        swage_core::secret_masking::mask_record_text(&mut opening, &[TOKEN.to_owned()]);
        assert!(!opening.contains(TOKEN));
        record.opening = serde_json::from_str(&opening).unwrap();
    }
    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    conversation.turn("Second").await;

    let request = &conversation.requests()[1];
    assert!(!holds(request, "Release with ["));
    assert!(system_text(request).contains("Release with the stored token."));
    assert_eq!(conversation.accounts().await[1]["opened_for"], "secret");
}

#[tokio::test]
async fn a_folder_attached_and_then_detached_is_out_of_the_notes_that_told_of_it() {
    let conversation =
        Conversation::new(["One.", "Two.", "Three.", "Four."].map(says).to_vec()).await;
    conversation.turn("First").await;
    let (folder, id) = conversation.attach_folder("Follow the project.").await;
    conversation.turn("Second").await;
    // What is edited or deleted in a folder the agent still has is told.
    std::fs::remove_file(folder.path().join("AGENTS.md")).unwrap();
    conversation.turn("Third").await;
    conversation
        .storage
        .delete_workspace_attachment(id)
        .await
        .unwrap();
    conversation.turn("Fourth").await;

    let requests = conversation.requests();
    assert!(last_words(&requests[1]).contains("Follow the project."));
    assert!(goes_on_from(&requests[2], &requests[1]));
    assert!(!holds(&requests[3], "Follow the project."));
    assert!(!holds(
        &requests[3],
        folder.path().canonicalize().unwrap().to_str().unwrap()
    ));
    assert_eq!(conversation.accounts().await[3]["opened_for"], "taken_away");
}

/// Plays Claude Code: keeps what each run is started with in a folder of the
/// run's own beside itself, and answers in the conversation it is told to go
/// on with, or in one it names for the run.
const CLAUDE: &str = r#"#!/bin/sh
case "$*" in
*"auth status") echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}'; exit ;;
esac
cd "$(dirname "$0")" || exit
run=1
while [ -e "run-$run" ]; do run=$((run + 1)); done
mkdir "run-$run"
conversation="conversation-$run"
while [ $# -gt 0 ]; do
    case "$1" in
    --model) printf %s "$2" > "run-$run/model"; shift ;;
    --resume) printf %s "$2" > "run-$run/resumed"; conversation=$2; shift ;;
    --append-system-prompt-file) cat "$2" > "run-$run/instructions"; shift ;;
    esac
    shift
done
IFS= read -r asked
printf '%s\n' "$asked" > "run-$run/asked"
cat <<SAID
{"type":"system","subtype":"init","session_id":"$conversation","mcp_servers":[{"name":"session","status":"connected"}]}
{"type":"stream_event","event":{"type":"message_start","message":{"id":"m$run","model":"a-model"}}}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done."}}}
{"type":"result","subtype":"success","is_error":false,"result":""}
SAID
"#;

/// How a note of a change begins.
const NOTE: &str = "[Platform note: Swage added this note";

/// The installed Claude Code a conversation's turns run in.
struct Claude {
    folder: tempfile::TempDir,
}

impl Claude {
    fn installed() -> Self {
        let folder = tempfile::tempdir().unwrap();
        swage_sandbox::fixtures::write_executable(&folder.path().join("claude"), CLAUDE);
        Self { folder }
    }

    /// Run the turns under `config` in this program, on `model`.
    fn serve(&self, config: &mut swage_config::ResolvedConfig, model: &str) {
        config.providers.entries.insert(
            "subscription".into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::ClaudeSubscription,
                command: Some(self.folder.path().join("claude").display().to_string()),
                ..Default::default()
            },
        );
        config.models.default = "claude".into();
        config.models.entries.insert(
            "claude".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "subscription".into(),
                model_id: model.into(),
                ..Default::default()
            },
        );
    }

    fn ran(&self, run: usize, what: &str) -> Option<String> {
        let run = self.folder.path().join(format!("run-{run}"));
        assert!(run.is_dir(), "the program was not run for this turn");
        std::fs::read_to_string(run.join(what)).ok()
    }

    /// The conversation of its own the program was told to go on with.
    fn resumed(&self, run: usize) -> Option<String> {
        self.ran(run, "resumed")
    }

    /// The message alone that it was handed.
    fn asked(&self, run: usize) -> String {
        let line = self.ran(run, "asked").unwrap();
        let message: serde_json::Value = serde_json::from_str(&line).unwrap();
        message["message"]["content"].as_str().unwrap().to_owned()
    }

    /// The instructions and the message it was handed.
    fn handed(&self, run: usize) -> String {
        format!(
            "{}{}",
            self.ran(run, "instructions").unwrap_or_default(),
            self.asked(run)
        )
    }
}

/// A value quoted in a note is still in the program's own conversation once
/// the opening the note belonged to has been replaced and the note with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_starts_another_conversation_once_a_note_it_holds_quotes_a_secret() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    let guidance = conversation.root().join("AGENTS.md");
    let without_shout = |config: &mut swage_config::ResolvedConfig| {
        claude.serve(config, "a-model");
        config.runtime.tools.permissions.deny = vec!["shout".into()];
    };
    conversation.configure(without_shout);
    conversation.turn("First").await;
    std::fs::write(&guidance, format!("Release with {TOKEN}.")).unwrap();
    conversation.turn("Second").await;
    assert_eq!(claude.resumed(2).as_deref(), Some("conversation-1"));
    assert!(claude.handed(2).contains(TOKEN));

    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    conversation.configure(|config| claude.serve(config, "a-model"));
    conversation.turn("Third").await;
    conversation.store_secret(TOKEN).await;
    conversation.turn("Fourth").await;

    let accounts = conversation.accounts().await;
    assert_eq!(accounts[2]["opened_for"], "tools");
    assert_eq!(claude.resumed(3).as_deref(), Some("conversation-1"));
    assert_eq!(accounts[3]["opened_for"], "secret");
    assert_eq!(claude.resumed(4), None);
    assert!(claude.handed(4).contains("[user] First"));
    assert!(!claude.handed(4).contains(TOKEN));
}

/// Where the new opening says all that the program was sent, the program goes
/// on, and still starts another once something of it is taken away.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_goes_on_through_a_change_of_model_or_tools_while_its_opening_stands() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    let guidance = conversation.root().join("AGENTS.md");
    std::fs::write(&guidance, format!("Release with {TOKEN}.")).unwrap();
    conversation.configure(|config| {
        claude.serve(config, "a-model");
        config.runtime.tools.permissions.deny = vec!["shout".into()];
    });
    conversation.turn("First").await;
    conversation.configure(|config| claude.serve(config, "a-model"));
    conversation.turn("Second").await;
    conversation.configure(|config| claude.serve(config, "another-model"));
    conversation.turn("Third").await;
    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    conversation.store_secret(TOKEN).await;
    conversation.turn("Fourth").await;

    let opened_for = conversation.opened_for().await;
    assert_eq!(opened_for, ["first", "tools", "model", "secret"]);
    assert_eq!(claude.resumed(2).as_deref(), Some("conversation-1"));
    assert_eq!(claude.resumed(3).as_deref(), Some("conversation-1"));
    assert_eq!(claude.ran(3, "model").as_deref(), Some("another-model"));
    assert_eq!(claude.resumed(4), None);
    assert!(!claude.handed(4).contains(TOKEN));
}

/// A new version of Swage alters some of its tools, which opens every
/// conversation afresh. A program is given its tools anew each turn, so it
/// goes on, with a note it was told among what it holds: once a value in that
/// is stored as a secret it starts another.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_goes_on_where_an_upgrade_altered_the_tools() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    conversation.configure(|config| claude.serve(config, "a-model"));
    conversation.turn("First").await;
    let guidance = conversation.root().join("AGENTS.md");
    std::fs::write(&guidance, format!("Release with {TOKEN}.")).unwrap();
    conversation.turn("Second").await;
    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    conversation.turn("Third").await;
    conversation.upgrade().await;
    conversation.turn("Fourth").await;
    conversation.upgrade().await;
    conversation.turn("Fifth").await;
    conversation.store_secret(TOKEN).await;
    conversation.turn("Sixth").await;

    let opened_for = conversation.opened_for().await;
    assert_eq!(
        opened_for,
        ["first", "first", "first", "tools", "tools", "secret"]
    );
    for run in 2..=5 {
        assert_eq!(claude.resumed(run).as_deref(), Some("conversation-1"));
    }
    assert_eq!(claude.resumed(6), None);
    assert!(!claude.handed(6).contains(TOKEN));
}

/// What a program was told of a change stands in its own conversation, where
/// new instructions do not reach it. So where they change again as a new
/// version of Swage opens the conversation afresh, it is told that too, as it
/// would have been without the new version, however many of them there were.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_told_what_changed_again_where_an_upgrade_altered_the_tools() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    conversation.configure(|config| claude.serve(config, "a-model"));
    let guidance = conversation.root().join("AGENTS.md");
    conversation.turn("First").await;
    std::fs::write(&guidance, "Release on Mondays.").unwrap();
    conversation.turn("Second").await;
    std::fs::write(&guidance, "Release on Tuesdays.").unwrap();
    conversation.upgrade().await;
    conversation.turn("Third").await;
    conversation.turn("Fourth").await;
    conversation.upgrade().await;
    conversation.turn("Fifth").await;
    std::fs::write(&guidance, "Release on Wednesdays.").unwrap();
    conversation.upgrade().await;
    conversation.turn("Sixth").await;
    std::fs::remove_file(&guidance).unwrap();
    conversation.upgrade().await;
    conversation.turn("Seventh").await;

    assert_eq!(
        conversation.opened_for().await,
        [
            "first", "first", "tools", "tools", "tools", "tools", "tools"
        ]
    );
    for run in 2..=7 {
        assert_eq!(claude.resumed(run).as_deref(), Some("conversation-1"));
    }
    for (run, day) in [(2, "Mondays"), (3, "Tuesdays"), (6, "Wednesdays")] {
        assert!(claude.asked(run).contains(day), "turn {run}");
    }
    for run in [1, 4, 5] {
        let asked = claude.asked(run);
        assert!(!asked.contains(NOTE), "turn {run}: {asked}");
    }
    assert!(claude.asked(7).contains("set aside what you were told"));
    assert!(claude.asked(7).contains("Wednesdays"));
}

/// What a program has only in its instructions is given it anew, so there is
/// nothing to tell of a change to it; and a model that no program runs is
/// sent the conversation again without the notes it carried.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_told_afresh_only_to_a_program_that_was_told_of_it_before() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    conversation.configure(|config| claude.serve(config, "a-model"));
    let guidance = conversation.root().join("AGENTS.md");
    conversation.turn("First").await;
    std::fs::write(&guidance, "Release on Mondays.").unwrap();
    conversation.upgrade().await;
    conversation.turn("Second").await;
    std::fs::write(&guidance, "Release on Tuesdays.").unwrap();
    conversation.turn("Third").await;
    std::fs::write(&guidance, "Release on Wednesdays.").unwrap();
    // The conversation's model, now one that no program runs. The turn finds
    // no provider for it here, but only once what it opens with is settled.
    conversation.configure(|config| {
        config.models.default = "claude".into();
        config.set_default_model_id("another-model".into());
    });
    conversation.turn("Fourth").await;

    assert_eq!(claude.resumed(2).as_deref(), Some("conversation-1"));
    assert!(claude.handed(2).contains("Release on Mondays."));
    assert!(!claude.asked(2).contains(NOTE));
    assert!(claude.asked(3).contains("Tuesdays"));
    let db = conversation.storage.db.lock().await;
    let fourth = &db.turn_openings[&db.turns_written[3]];
    assert_eq!(fourth.opened_for.as_deref(), Some("model"));
    assert_eq!(fourth.told_text, None);
}

/// A skill's instructions that a call was answered with, and a tool that was
/// withdrawn, stand in the program's conversation as what it was told does.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_told_of_a_skill_it_loaded_and_a_tool_given_back_where_an_upgrade_opens_afresh()
 {
    let conversation = Conversation::new(vec![loads_filing("load"), says("One.")]).await;
    let claude = Claude::installed();
    conversation.write_skill("filing", "File it under F.");
    conversation.turn("First").await;
    let deny = |denied: &[&str]| {
        let denied: Vec<_> = denied.iter().map(ToString::to_string).collect();
        conversation.configure(|config| {
            claude.serve(config, "a-model");
            config.runtime.tools.permissions.deny = denied;
        });
    };
    deny(&[]);
    conversation.turn("Second").await;
    // As if the program had made the call that loaded the skill.
    {
        let mut db = conversation.storage.db.lock().await;
        db.tool_calls[0].turn_id = db.turns_written[1];
    }
    deny(&["shout"]);
    conversation.turn("Third").await;
    deny(&[]);
    conversation.write_skill("filing", "File it under G.");
    conversation.upgrade().await;
    conversation.turn("Fourth").await;
    conversation.turn("Fifth").await;

    assert_eq!(conversation.opened_for().await[3], "tools");
    for run in 2..=4 {
        assert_eq!(claude.resumed(run).as_deref(), Some("conversation-1"));
    }
    assert!(claude.asked(2).contains("not yours to call: shout"));
    let asked = claude.asked(3);
    assert!(asked.contains("yours to call again: shout"), "{asked}");
    assert!(asked.contains("File it under G."), "{asked}");
    assert!(!claude.asked(4).contains(NOTE));
}

/// An assembly that leaves out other parts than before opens a conversation
/// afresh. A program goes on through that too, unless it was told of a part
/// now left out: nothing would tell it that this no longer stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_goes_on_through_another_assembly_that_keeps_what_it_was_told_of() {
    for (left_out, goes_on) in [("working_norms", true), ("prompts", false)] {
        let conversation = Conversation::new(Vec::new()).await;
        let claude = Claude::installed();
        conversation.write_assembly("bare", &[]);
        conversation.configure(|config| {
            claude.serve(config, "a-model");
            config.runtime.context.assembly = "bare".into();
        });
        conversation.turn("First").await;
        let guidance = conversation.root().join("AGENTS.md");
        std::fs::write(&guidance, "Release on Mondays.").unwrap();
        conversation.turn("Second").await;
        std::fs::write(&guidance, "Release on Tuesdays.").unwrap();
        conversation.write_assembly("bare", &[left_out]);
        conversation.turn("Third").await;

        assert_eq!(
            conversation.opened_for().await,
            ["first", "first", "assembly"],
            "without {left_out}"
        );
        let expected = goes_on.then_some("conversation-1");
        assert_eq!(claude.resumed(3).as_deref(), expected, "without {left_out}");
        if goes_on {
            assert!(claude.asked(3).contains("Tuesdays"));
            continue;
        }
        // What the assembly leaves out is in nothing the program is sent, and
        // so there is nothing to take back later.
        assert!(!claude.handed(3).contains("Tuesdays"));
        assert!(!claude.asked(3).contains(NOTE));
        let account = &conversation.accounts().await[2];
        assert!(account.get("told").is_none(), "{account}");
        conversation.turn("Fourth").await;
        assert_eq!(claude.resumed(4).as_deref(), Some("conversation-3"));
        assert!(!claude.asked(4).contains(NOTE));
    }
}

/// Where a plugin writes the summaries, each turn over the threshold is
/// summarised again. A program goes on through that while what it was sent
/// ahead of the conversation stands, an upgrade behind it or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_goes_on_where_a_plugin_summarises_what_is_sent() {
    // The conversation's own store holds no plugins.
    let plugins_root = tempfile::tempdir().unwrap();
    let store = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let with_plugins = AppState::new_with_config_root(
        Arc::clone(&store) as Arc<dyn swage_storage::store::Storage>,
        store,
        Arc::new(crate::test_support::PendingProvider),
        swage_config::ResolvedConfig::default(),
        ToolDispatcher::allow_all(vec![]),
        None,
        plugins_root.path().to_path_buf(),
    );
    let plugins = &with_plugins.plugins;
    let package = tempfile::tempdir().unwrap();
    std::fs::write(
        package.path().join("plugin.toml"),
        "name = \"gist\"\nversion = \"1\"\ndescription = \"Summarises.\"\n\
         script = \"plugin.js\"\ngrants = [\"model\"]\n\
         variant_of = [\"slot.succession\"]\n\
         [[provides.slots]]\nname = \"succession\"\n",
    )
    .unwrap();
    std::fs::write(
        package.path().join("plugin.js"),
        r#"swage.provide.slot("succession", () => ({ summary: "The gist." }));"#,
    )
    .unwrap();
    plugins
        .install(package.path(), &[], None)
        .await
        .expect("installs");
    plugins
        .set_enablement("gist", None, true, None)
        .await
        .expect("enables");
    for upgraded in [false, true] {
        let mut conversation = Conversation::new(Vec::new()).await;
        conversation.state.plugins = Arc::clone(plugins);
        let claude = Claude::installed();
        // The conversation keeps to the variant its first turn drew.
        let summarised_by_the_plugin = |config: &mut swage_config::ResolvedConfig| {
            claude.serve(config, "a-model");
            config.experimentation.locations.insert(
                "slot.succession".into(),
                swage_config::model::ExperimentLocationConfig {
                    enabled: true,
                    forced_variant: Some("gist".into()),
                },
            );
        };
        conversation.configure(summarised_by_the_plugin);
        conversation.turn("First").await;
        // The opening the upgrade makes afresh notes what the program was told
        // under the one before.
        if upgraded {
            std::fs::write(conversation.root().join("AGENTS.md"), "Release on Mondays.").unwrap();
        }
        conversation.turn("Second").await;
        if upgraded {
            conversation.upgrade().await;
        }
        conversation.turn("Third").await;
        conversation.configure(|config| {
            summarised_by_the_plugin(config);
            config.runtime.context.compaction_threshold =
                Some(swage_protocol::client::settings::CompactionThresholdConfig::Messages(2));
        });
        conversation.turn("Fourth").await;
        conversation.turn("Fifth").await;

        let db = conversation.storage.db.lock().await;
        let report = &db.snapshots[&db.turns_written[3]].0;
        assert!(report.contains("The gist."), "{report}");
        drop(db);
        for run in 2..=5 {
            assert_eq!(
                claude.resumed(run).as_deref(),
                Some("conversation-1"),
                "turn {run}, upgraded: {upgraded}"
            );
        }
    }
}

/// A budget cuts what is sent of the conversation, not what the program keeps
/// of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_goes_on_where_a_note_is_cut_from_what_is_sent() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    conversation.configure(|config| claude.serve(config, "a-model"));
    let guidance = conversation.root().join("AGENTS.md");
    conversation.turn("First").await;
    std::fs::write(&guidance, "Release on Mondays.").unwrap();
    conversation.turn("Second").await;
    conversation.configure(|config| {
        claude.serve(config, "a-model");
        config.runtime.context.budget = Some(1);
    });
    conversation.turn("Third").await;
    std::fs::write(&guidance, "Release on Tuesdays.").unwrap();
    conversation.turn("Fourth").await;

    assert_eq!(conversation.opened_for().await[3], "compaction");
    for run in 2..=4 {
        assert_eq!(claude.resumed(run).as_deref(), Some("conversation-1"));
    }
    assert!(claude.asked(4).contains("Tuesdays"));
}

/// What corrects something the program was told goes in the conversation. An
/// assembly that sends none of it sends no correction either, so a program
/// that would go on by what it was told begins again, and the turn is not
/// recorded as having told of the change.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_starts_another_conversation_where_the_assembly_leaves_out_a_correction() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    conversation.write_assembly("bare", &[]);
    conversation.configure(|config| {
        claude.serve(config, "a-model");
        config.runtime.context.assembly = "bare".into();
    });
    let guidance = conversation.root().join("AGENTS.md");
    conversation.turn("First").await;
    std::fs::write(&guidance, "Release on Mondays.").unwrap();
    conversation.turn("Second").await;
    assert!(claude.asked(2).contains("Mondays"));
    std::fs::write(&guidance, "Release on Tuesdays.").unwrap();
    conversation.write_assembly("bare", &["history"]);
    conversation.turn("Third").await;

    assert_eq!(claude.resumed(3), None, "it still holds Mondays");
    assert_eq!(claude.asked(3), "Third");
    assert!(claude.handed(3).contains("Tuesdays"));
    let account = &conversation.accounts().await[2];
    assert!(account.get("told").is_none(), "{account}");
    let db = conversation.storage.db.lock().await;
    let third = &db.turn_openings[&db.turns_written[2]];
    assert_eq!(third.told_text, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_starts_another_conversation_once_reference_material_is_archived() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    conversation.configure(|config| claude.serve(config, "a-model"));
    let reference = conversation
        .attach_reference("Rates", "The rate is nine.")
        .await;
    conversation.turn("First").await;
    conversation.turn("Second").await;
    conversation
        .storage
        .archive_material(reference)
        .await
        .unwrap();
    conversation.turn("Third").await;

    assert!(claude.handed(1).contains("The rate is nine."));
    assert_eq!(claude.resumed(2).as_deref(), Some("conversation-1"));
    assert_eq!(claude.resumed(3), None);
    assert!(!claude.handed(3).contains("The rate is nine."));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_starts_another_conversation_where_what_it_was_sent_cannot_be_read_back() {
    let conversation = Conversation::new(Vec::new()).await;
    let claude = Claude::installed();
    conversation.configure(|config| claude.serve(config, "a-model"));
    conversation.turn("First").await;
    for record in conversation
        .storage
        .db
        .lock()
        .await
        .turn_openings
        .values_mut()
    {
        record.opening = Some(serde_json::json!({}));
    }
    conversation.turn("Second").await;
    assert_eq!(claude.resumed(2), None);
    assert!(claude.handed(2).contains("[user] First"));
}

/// Codex is asked for a thread to go on with, or for a new one, as the first
/// thing in each turn. It goes on through a change of model alone, since each
/// of its turns is told the model it runs on.
#[tokio::test(flavor = "multi_thread")]
async fn codex_starts_another_thread_once_a_note_it_holds_quotes_a_secret() {
    let mut conversation = Conversation::new(Vec::new()).await;
    let (client_side, server_side) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_side);
    let (server_read, server_write) = tokio::io::split(server_side);
    conversation.state.codex_supervisor = swage_codex::AppServerSupervisor::with_client(
        swage_codex::AppServerConfig::codex(conversation.root().join("codex")),
        swage_codex::AppServerClient::new(
            client_write,
            client_read,
            std::time::Duration::from_secs(5),
        ),
    );
    let opens = |method: &str, thread: &str| {
        serde_json::json!({
            "receive": {"method": method},
            "send": [{"jsonrpc": "2.0", "id": "$request_id", "result": {"thread": {"id": thread}}}],
        })
    };
    let replies = |thread: &str, turn: &str| {
        serde_json::json!({
            "receive": {"method": "turn/start", "params": {"threadId": thread}},
            "send": [
                {"jsonrpc": "2.0", "id": "$request_id", "result": {"turn": {"id": turn}}},
                {"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"delta": "Done."}},
                {"jsonrpc": "2.0", "method": "turn/completed",
                 "params": {"turn": {"id": turn, "status": "completed", "error": null}}},
            ],
        })
    };
    // Asked once the turn is over.
    let tidies = |thread: &str| {
        serde_json::json!({
            "receive": {
                "method": "thread/backgroundTerminals/clean",
                "params": {"threadId": thread},
            },
            "send": [{"jsonrpc": "2.0", "id": "$request_id", "result": {}}],
        })
    };
    let scenario = serde_json::json!({"steps": [
        opens("thread/start", "one"),
        replies("one", "first"),
        tidies("one"),
        opens("thread/resume", "one"),
        replies("one", "second"),
        tidies("one"),
        opens("thread/resume", "one"),
        replies("one", "third"),
        tidies("one"),
        opens("thread/resume", "one"),
        replies("one", "fourth"),
        tidies("one"),
        opens("thread/start", "two"),
        replies("two", "fifth"),
        tidies("two"),
    ]});
    let server = tokio::spawn(async move {
        swage_codex::fake::run_scenario(
            &scenario,
            tokio::io::BufReader::new(server_read),
            server_write,
        )
        .await
    });
    let on = |model: &'static str| {
        move |config: &mut swage_config::ResolvedConfig| {
            *config = crate::test_support::codex_turn_config();
            config.models.entries.get_mut("codex").unwrap().model_id = model.into();
        }
    };
    let guidance = conversation.root().join("AGENTS.md");
    conversation.configure(on("a-model"));
    conversation.turn("First").await;
    conversation.configure(on("another-model"));
    conversation.turn("Second").await;
    std::fs::write(&guidance, format!("Release with {TOKEN}.")).unwrap();
    conversation.turn("Third").await;
    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    conversation.configure(on("a-model"));
    conversation.turn("Fourth").await;
    conversation.store_secret(TOKEN).await;
    conversation.turn("Fifth").await;

    let asked = server.await.unwrap().expect("Codex is asked as expected");
    let turns: Vec<_> = asked.chunks(3).collect();
    let models: Vec<_> = turns
        .iter()
        .map(|turn| &turn[1]["params"]["model"])
        .collect();
    assert_eq!(
        models,
        [
            "a-model",
            "another-model",
            "another-model",
            "a-model",
            "a-model"
        ]
    );
    let told_the_token = |turn: &[serde_json::Value]| {
        turn.iter()
            .any(|request| request.to_string().contains(TOKEN))
    };
    assert!(told_the_token(turns[2]));
    assert!(turns[3][1].to_string().contains("the stored token"));
    assert!(!told_the_token(turns[4]));
    assert!(turns[4][1].to_string().contains("First"));
    let accounts = conversation.accounts().await;
    assert_eq!(accounts[1]["opened_for"], "model");
    assert_eq!(accounts[3]["opened_for"], "model");
    assert_eq!(accounts[4]["opened_for"], "secret");
}

fn loads_filing(call: &str) -> Vec<StreamChunk> {
    calls(
        call,
        "skill_activate",
        serde_json::json!({"name": "filing"}),
    )
}

#[tokio::test]
async fn a_skill_switched_off_is_told_again_each_time_it_was_loaded_since() {
    let conversation = Conversation::new(vec![
        loads_filing("first"),
        says("One."),
        says("Two."),
        loads_filing("second"),
        says("Three."),
        says("Four."),
        says("Five."),
    ])
    .await;
    conversation.write_skill("filing", "File it under F.");
    let switch_off = || {
        conversation
            .storage
            .deactivate_skill(conversation.session_id, "filing")
    };
    conversation.turn("First").await;
    switch_off().await.unwrap();
    conversation.turn("Second").await;
    conversation.turn("Third").await;
    switch_off().await.unwrap();
    conversation.turn("Fourth").await;
    conversation.turn("Fifth").await;

    let requests = conversation.requests();
    let gone = "set aside what you were told about them: The skill filing";
    assert!(last_words(&requests[2]).contains(gone));
    assert!(result_of(&requests[4], "second").contains("File it under F."));
    assert!(last_words(&requests[5]).contains(gone));
    assert!(!last_words(&requests[6]).contains(gone));
    assert!(goes_on_from(&requests[6], &requests[5]));
}

#[tokio::test]
async fn a_skill_switched_off_stays_off_where_the_conversation_opens_afresh() {
    let conversation = Conversation::new(vec![
        loads_filing("load"),
        says("One."),
        says("Two."),
        says("Three."),
        says("Four."),
    ])
    .await;
    conversation.configure(|config| {
        config.runtime.tools.permissions.deny = vec!["echo".into()];
    });
    conversation.write_skill("filing", "File it under F.");
    let gone = "set aside what you were told about them: The skill filing";
    conversation.turn("First").await;
    conversation
        .storage
        .deactivate_skill(conversation.session_id, "filing")
        .await
        .unwrap();
    conversation.turn("Second").await;
    conversation.configure(|_| {});
    conversation.turn("Third").await;
    conversation.turn("Fourth").await;

    let requests = conversation.requests();
    assert!(
        last_words(&requests[3]).contains(gone),
        "{}",
        last_words(&requests[3])
    );
    assert!(!last_words(&requests[4]).contains(gone));
    assert!(goes_on_from(&requests[4], &requests[3]));
    let accounts = conversation.accounts().await;
    assert_eq!(accounts[2]["opened_for"], "tools");
    assert_eq!(accounts[2]["told"], serde_json::json!(["The skill filing"]));
    assert_eq!(accounts[3]["first_sent_by"], accounts[2]["first_sent_by"]);
}

#[tokio::test]
async fn a_skill_switched_off_stays_off_where_the_runtime_cuts_the_conversation() {
    let conversation = Conversation::new(vec![
        loads_filing("load"),
        says("One."),
        says("Two."),
        says("Three."),
    ])
    .await;
    conversation.write_skill("filing", "File it under F.");
    conversation.turn("First").await;
    conversation
        .storage
        .deactivate_skill(conversation.session_id, "filing")
        .await
        .unwrap();
    conversation.turn("Second").await;
    let ahead = opening(&conversation.requests()[0]).1.len();
    conversation.configure(|config| {
        config.runtime.context.compaction_threshold = Some(
            swage_protocol::client::settings::CompactionThresholdConfig::Messages(ahead as u32 + 1),
        );
    });
    conversation.turn("Third").await;

    let requests = conversation.requests();
    let cut = requests.last().unwrap();
    assert_eq!(cut.messages.len(), ahead + 1);
    assert!(last_words(cut).contains("set aside what you were told about them: The skill filing"));
}

/// A conversation told of a folder and of a value in the operator's guidance,
/// before the folder's trust is withdrawn and the value stored as a secret.
async fn told_then_taken_away() -> (Conversation, tempfile::TempDir) {
    let conversation = Conversation::new(vec![says("One."), says("Two.")]).await;
    let guidance = conversation.root().join("AGENTS.md");
    std::fs::write(&guidance, "Release with tok-5f1e0c9a77.").unwrap();
    let (folder, id) = conversation.attach_folder("Follow the project.").await;
    conversation.turn("First").await;
    let requests = conversation.requests();
    assert!(holds(&requests[0], "Follow the project."));
    assert!(holds(&requests[0], "tok-5f1e0c9a77"));

    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    conversation.store_secret("tok-5f1e0c9a77").await;
    conversation
        .storage
        .set_workspace_trust(id, false)
        .await
        .unwrap();
    (conversation, folder)
}

fn assert_taken_away(conversation: &Conversation) {
    let requests = conversation.requests();
    assert_eq!(requests.len(), 2);
    assert!(holds(&requests[1], "Release with the stored token."));
    assert!(!holds(&requests[1], "Follow the project."));
    assert!(!holds(&requests[1], "tok-5f1e0c9a77"));
}

#[tokio::test]
async fn a_schedules_run_is_not_sent_what_was_taken_away() {
    let (conversation, _folder) = told_then_taken_away().await;
    let turn_id = crate::automated_turn::create_placeholder_turn(
        &conversation.state,
        conversation.session_id,
        "gateway",
        "Second",
    )
    .await
    .unwrap();
    crate::automated_turn::run_placeholder_turn(
        &conversation.state,
        conversation.session_id,
        "Second",
        turn_id,
    )
    .await
    .unwrap();
    assert_taken_away(&conversation);
}

#[tokio::test]
async fn a_workflows_worker_is_not_sent_what_was_taken_away() {
    let (conversation, _folder) = told_then_taken_away().await;
    crate::turn::process_turn_with_composition_and_model(
        &conversation.state,
        conversation.session_id,
        None,
        TurnInput::from("Second").with_origin(swage_storage::MessageOrigin::Workflow),
        Some(crate::turn_queue::TurnEventReader::new(
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        crate::turn::TurnAttendance::Unattended,
        crate::turn::DispatchContextComposition::default(),
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    assert_taken_away(&conversation);
}

fn discovery_tools(conversation: &Conversation, denied: &[&str]) {
    let mut config = sandboxed_turn_config();
    config.runtime.tools.permissions.allow = vec!["*".into()];
    config.runtime.tools.permissions.deny = denied.iter().map(|name| (*name).to_owned()).collect();
    config.runtime.tools.browser.binary_path =
        Some(std::env::current_exe().unwrap().display().to_string());
    let dispatcher = crate::startup::build_tool_dispatcher_with_browser(
        &config,
        conversation.state.storage.clone(),
        true,
    );
    conversation
        .state
        .replace_runtime(config, conversation.state.active_provider(), dispatcher);
}

#[tokio::test]
async fn a_reference_restored_for_the_cache_cannot_reintroduce_a_secret() {
    let conversation = Conversation::new(vec![says("One."), says("Two.")]).await;
    discovery_tools(&conversation, &[]);
    conversation.turn("First").await;

    // The still available search tool would refer to the withdrawn skill
    // loader only if the earlier list were kept.
    let value = swage_context::tool_discovery::SEARCH_LOADS_SKILLS.trim();
    conversation.store_secret(value).await;
    discovery_tools(&conversation, &["skill_activate"]);
    conversation.turn("Second").await;

    let requests = conversation.requests();
    let references_value = |request: &CompletionRequest| {
        request.tool_definitions.iter().any(|tool| {
            tool["description"]
                .as_str()
                .is_some_and(|text| text.contains(value))
        })
    };
    assert!(references_value(&requests[0]));
    assert!(!references_value(&requests[1]));
    assert_eq!(conversation.accounts().await[1]["opened_for"], "secret");
}

#[tokio::test]
async fn discovery_keeps_the_opening_but_loses_access_to_a_withdrawn_tool() {
    let mut changed = Vec::new();
    for name in [
        "file_edit",
        "file_write",
        "file_read",
        "skill_activate",
        "shell",
        "browser_navigate",
    ] {
        let conversation = Conversation::new(vec![
            says("Ready."),
            calls("help", "tool_help", serde_json::json!({"tool": name})),
            says("Done."),
        ])
        .await;
        discovery_tools(&conversation, &[]);
        conversation.turn("Hello.").await;
        discovery_tools(&conversation, &[name]);
        conversation.turn("Is it still available?").await;
        let requests = conversation.requests();
        assert!(holds(&requests[0], name), "{name}");
        assert!(
            requests[0]
                .tool_definitions
                .iter()
                .any(|t| t["name"] == "tool_search")
        );
        let refused = requests[2].messages.iter()
            .filter_map(ChatMessage::tool_replay)
            .flatten()
            .any(|part| matches!(part, ToolReplayPart::ToolResult { call_id, is_error: true, .. } if call_id == "help"));
        assert!(refused, "help still available for {name}");
        if !goes_on_from(&requests[1], &requests[0]) {
            changed.push(name);
        }
    }
    assert!(
        changed.is_empty(),
        "Lost the original opening on withdrawal of {changed:?}"
    );
}

#[tokio::test]
async fn a_specialists_skill_list_stays_bounded_with_or_without_the_discovery_tools() {
    for (denied, full) in [
        (&["skill_activate"][..], false),
        (&["tool_help", "skill"], false),
        (&["tool_search", "skill"], false),
        (&["tool_search", "tool_help", "skill"], false),
        (&["tool_search", "skill_activate"], false),
        (&[][..], false),
        (&["skill_activate"], true),
        (&["tool_help"], true),
    ] {
        let can_load = !denied.contains(&"skill_activate");
        let search = !full && can_load && !denied.contains(&"tool_search");
        let last = "filing-in-department-319";
        let mut rounds = Vec::new();
        if can_load && !full {
            rounds.push(if search {
                calls(
                    "find",
                    "tool_search",
                    serde_json::json!({"kind":"skill","query":"department 319"}),
                )
            } else {
                calls(
                    "find",
                    "skill_activate",
                    serde_json::json!({"list_from":320,"name":""}),
                )
            });
            rounds.push(calls(
                "load",
                "skill_activate",
                serde_json::json!({"name":last, "list_from":0}),
            ));
        }
        rounds.push(says("Done."));
        let conversation = Conversation::new(rounds).await;
        conversation.configure(|config| {
            config.runtime.tools.permissions.allow = vec!["*".into()];
            config.runtime.tools.permissions.deny =
                denied.iter().map(|name| (*name).into()).collect();
            if full {
                config.experimentation.locations.insert(
                    crate::experimentation::LOCATION_TOOL_OFFER.into(),
                    swage_config::model::ExperimentLocationConfig {
                        enabled: true,
                        forced_variant: Some("in-full".into()),
                    },
                );
            }
        });
        let names = (0..320)
            .map(|i| format!("filing-in-department-{i:03}"))
            .collect::<Vec<_>>();
        for name in &names {
            conversation.write_skill(name, "File it.");
        }
        conversation.turn("Hello").await;
        let requests = conversation.requests();
        let request = &requests[0];
        let text = system_text(request);
        let listed = names.iter().filter(|name| text.contains(*name)).count();
        assert!(listed > 0, "{denied:?}");
        assert_eq!(listed == names.len(), full, "{denied:?}: {listed}");
        let definition = |name| {
            request
                .tool_definitions
                .iter()
                .find(|tool| tool["name"] == name)
        };
        assert_eq!(definition("tool_search").is_some(), search, "{denied:?}");
        assert_eq!(definition("skill_activate").is_some(), can_load);
        if can_load && !full {
            assert!(!text.contains(last));
            if search {
                assert!(text.contains("tool_search"));
                let description = definition("tool_search").unwrap()["description"]
                    .as_str()
                    .unwrap();
                for name in ["tool_help", "tool_call", "skill_activate"] {
                    assert_eq!(
                        description.contains(name),
                        definition(name).is_some(),
                        "{name}: {description}"
                    );
                }
            } else {
                assert!(text.contains("list_from"));
            }
            let result = result_of(&requests[1], "find");
            assert!(!result.contains("File it."));
            let found: serde_json::Value =
                serde_json::from_str(&result).unwrap_or_else(|_| panic!("{result}"));
            let group = if search { "matches" } else { "skills" };
            assert_eq!(found[group][0]["name"], last, "{found}");
            assert_eq!(found[group][0]["description"], format!("About {last}"));
            assert!(result_of(&requests[2], "load").contains("File it."));
        }
    }
}

#[tokio::test]
async fn search_can_find_an_operator_loadable_skill_without_suggesting_a_withheld_loader() {
    let conversation = Conversation::new(vec![
        calls(
            "find",
            "tool_search",
            serde_json::json!({"query":"filing","kind":"skill"}),
        ),
        says("Done."),
    ])
    .await;
    discovery_tools(&conversation, &["skill_activate"]);
    conversation.write_skill("filing", "Private instructions.");
    conversation.turn("What skills are there for filing?").await;
    let requests = conversation.requests();
    let search = requests[0]
        .tool_definitions
        .iter()
        .find(|tool| tool["name"] == "tool_search")
        .unwrap();
    assert!(
        !search["description"]
            .as_str()
            .unwrap()
            .contains("skill_activate")
    );
    let result = result_of(&requests[1], "find");
    assert!(result.contains("About filing"), "{result}");
    assert!(!result.contains("Private instructions."));
}
