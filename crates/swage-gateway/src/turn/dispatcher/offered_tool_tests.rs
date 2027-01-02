use swage_core::StreamChunk;
use swage_protocol::client::question::{QuestionPlace, RememberedFor};
use swage_protocol::client::resource::Resource;
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, NewTopic};
use swage_storage::store::{SessionStore, ThreadStore, TopicStore};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingProvider, MockProvider, MockStorage, MultiRoundMockProvider, SwageHomeGuard,
    WorkingDirReadTool, codex_turn_config, make_state_offering_memory_read,
    make_storage_with_session,
};
use crate::turn::test_support::tool_question;
use crate::turn::{TurnInput, process_turn};

/// A granted tool that still needs approval is offered whichever program
/// runs the turn's model: the turn pauses for the approval when it is called.
#[tokio::test]
async fn an_approval_gated_tool_is_offered_on_either_runtime() {
    use crate::tool::memory::MEMORY_READ_TOOL;
    use crate::turn::dispatcher::turn_offered_tools;

    let (state, _session_id, _captured) =
        make_state_offering_memory_read(&["*"], &[], None, None).await;
    let agent_config = swage_agent::AgentConfig::new("gateway");
    let no_answers = crate::question::SessionAnswers::default();
    let dispatcher = state.active_tool_dispatcher();
    let registry = dispatcher
        .registry()
        .for_agent(&agent_config.agent_id, Audience::Person);
    for mut config in [swage_config::ResolvedConfig::default(), codex_turn_config()] {
        config.runtime.tools.permissions.allow = vec!["*".into()];
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::model::RequireApprovalEntry::Simple(
                MEMORY_READ_TOOL.into(),
            )];
        assert!(
            turn_offered_tools(&state, &config, &agent_config, &registry, None, &no_answers)
                .is_offered(MEMORY_READ_TOOL),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_plugin_tool_discloses_its_action_scope_before_it_is_offered() {
    for (selector, alternatives, shared, condition) in [
        ("operation", "oneOf", "", ""),
        ("mode", "oneOf", "", ""),
        ("action", "anyOf", "", ""),
        (
            "mode",
            "anyOf",
            "dependentSchemas = { verbose = { required = [\"item\"] } }",
            "",
        ),
        (
            "mode",
            "oneOf",
            "",
            r#", if = { properties = { verbose = { const = true } }, required = ["verbose"] }, then = { required = ["item"] }"#,
        ),
        (
            "operation",
            "anyOf",
            "",
            r#", if = { properties = { verbose = { const = false } } }, else = { required = ["item"] }"#,
        ),
        (
            "action",
            "oneOf",
            "",
            r#", dependentRequired = { verbose = ["item"] }"#,
        ),
    ] {
        check_plugin_scope_and_help(selector, alternatives, shared, condition, false).await;
    }
    check_plugin_scope_and_help("mode", "oneOf", "", r#", required = ["source"]"#, true).await;
}

async fn check_plugin_scope_and_help(
    selector: &str,
    alternatives: &str,
    shared: &str,
    condition: &str,
    reference: bool,
) {
    use serde_json::json;
    use swage_storage::store::Storage;

    let conditional = !reference && (!shared.is_empty() || !condition.is_empty());
    let source = if reference {
        r##", source = { "$ref" = "#/properties/item" }"##
    } else {
        ""
    };
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::sqlite::SqliteStorage::in_memory().unwrap());
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Tool tests".into(),
            slug: "tool-tests".into(),
        },
    )
    .await
    .unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let package = root.path().join("fixture");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        r#"
name = "fixture"
version = "1"
description = "Tool approval fixture."
script = "plugin.js"
variant_of = ["tools.scoped_demo", "tools.whole_demo"]

[[provides.tools]]
name = "scoped_demo"
description = "Acts on an item."
action_argument = "operation"
[provides.tools.parameters]
type = "object"
required = ["operation"]
additionalProperties = false
SHARED
properties = { operation = { enum = ["read", "clear"] }, item = { type = "string" }, reason = { type = "string", description = "LONG" }, verbose = { type = "boolean" }SOURCE }
oneOf = [
    { properties = { operation = { const = "read" } }CONDITION },
    { properties = { operation = { enum = ["clear"] }, reason = true }, required = ["item"] },
]

[[provides.tools]]
name = "whole_demo"
description = "Reads an item."
parameters = { type = "object" }
"#
            .replace("operation", selector)
            .replace("oneOf", alternatives)
            .replace("SHARED", shared)
            .replace("SOURCE", source)
            .replace("CONDITION", condition)
            .replace("LONG", &"An item. ".repeat(400)),
    )
    .unwrap();
    std::fs::write(
        package.join("plugin.js"),
        r#"
swage.provide.tool("scoped_demo", () => null);
swage.provide.tool("whole_demo", () => null);
"#,
    )
    .unwrap();

    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("fixture", None, true, None)
        .await
        .unwrap();
    let place = QuestionPlace {
        session_id: session.id,
        topic_id: Some(topic.id),
        ..Default::default()
    };
    let answers = crate::question::SessionAnswers::applying_now(
        ["scoped_demo", "whole_demo"].map(|name| {
            swage_protocol::client::question::RememberedAnswer {
                subject: tool_question(name),
                remembered_for: RememberedFor::Session {
                    session_id: session.id,
                },
                leaves_out: Vec::new(),
            }
        }),
        &place,
        swage_protocol::client::question::AskingWork::Unread,
    );
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = vec!["*".into()];
    config.runtime.tools.permissions.require_approval = ["scoped_demo", "whole_demo"]
        .map(|name| swage_config::model::RequireApprovalEntry::Simple(name.into()))
        .into();
    let surface = session_tool_surface(
        &state,
        &config,
        "gateway",
        Audience::Person,
        None,
        Some(topic.id),
        Some(CompletionAttribution {
            session_id: session.id,
            turn_id: None,
        }),
        None,
        &answers,
        None,
        None,
    )
    .await;
    assert!(surface.registry.get("whole_demo").is_some());
    let tool = surface.registry.get("scoped_demo").unwrap();
    let subject = |operation: &str| {
        swage_tool::approval_subject::approval_subject(
            tool.as_ref(),
            &json!({(selector): operation}),
        )
    };
    assert!(!answers.cover(&subject("read")));
    assert!(subject("read").covers(&subject("read")));
    assert!(!subject("read").covers(&subject("clear")));
    let dispatcher = swage_tool::dispatch::ToolDispatcher::allow_all([Arc::clone(&tool)]);
    let ctx = swage_tool::context::MockToolContext::new("gateway", session.id.to_string());
    let missing = dispatcher
        .dispatch("scoped_demo", json!({(selector): "clear"}), &ctx, "gateway")
        .await
        .expect_err("clear needs an item");
    if alternatives == "oneOf" {
        assert!(
            missing
                .to_string()
                .contains("\"item\" is a required property"),
            "{missing}"
        );
    }

    let mut registry = dispatcher.registry().withholding(&[]);
    crate::turn::discovery::register(&mut registry, Arc::new(dispatcher)).unwrap();
    let help = registry.called("tool_help").unwrap();
    let ctx = crate::tool_executor::GatewayToolContext::new(
        &ctx,
        mpsc::unbounded_channel().0,
        state.storage.clone(),
    )
    .with_app_state(Some(state));
    let overview = help
        .execute(json!({"tool":"scoped_demo"}), &ctx)
        .await
        .unwrap();
    assert!(overview.get("arguments_schema").is_none());
    assert_eq!(
        overview["operations"],
        json!([{"name":"read"}, {"name":"clear"}])
    );
    for operation in ["read", "clear"] {
        let result = help
            .execute(json!({"tool":"scoped_demo", "operation":operation}), &ctx)
            .await
            .unwrap();
        let schema = &result["arguments_schema"];
        let fields = &schema["properties"];
        assert_eq!(fields[selector]["enum"], json!([operation]));
        assert!(fields.get("verbose").is_some());
        assert_eq!(fields.get("reason").is_some(), operation == "clear");
        assert_eq!(
            fields.get("item").is_some(),
            operation == "clear" || conditional || reference
        );
        let validator = jsonschema::validator_for(schema).unwrap();
        assert_eq!(
            validator.is_valid(&json!({(selector):"read", "verbose": true})),
            operation == "read" && !conditional && !reference
        );
        if reference {
            let read = json!({(selector):"read","source":"abc"});
            assert!(
                jsonschema::validator_for(&tool.parameters())
                    .unwrap()
                    .is_valid(&read)
            );
            assert_eq!(validator.is_valid(&read), operation == "read");
            assert!(!validator.is_valid(&json!({(selector):"read","source":123})));
        }
        if conditional {
            let verbose = json!({(selector):"read","verbose":true,"item":"a"});
            assert!(
                jsonschema::validator_for(&tool.parameters())
                    .unwrap()
                    .is_valid(&verbose)
            );
            assert_eq!(validator.is_valid(&verbose), operation == "read");
            assert_eq!(
                validator.is_valid(&json!({(selector):"read"})),
                operation == "read"
            );
        }
        assert_eq!(
            validator.is_valid(&json!({(selector):"clear", "item":"a"})),
            operation == "clear"
        );
        assert!(!validator.is_valid(&json!({(selector):"clear"})));
    }
    let whole = help
        .execute(json!({"tool":"scoped_demo", "whole":true}), &ctx)
        .await
        .unwrap();
    assert_eq!(whole["arguments_schema"], tool.parameters());
    assert!(
        help.execute(json!({"tool":"scoped_demo","operation":"unknown"}), &ctx)
            .await
            .is_err()
    );
}

/// An install set up as `config`, with each of `skills` switched as it says,
/// a topic in it, and `provider` for a model.
async fn install(
    config: &swage_config::ResolvedConfig,
    skills: &[(&str, bool)],
    provider: impl LlmProvider + 'static,
) -> (AppState, swage_storage::model::Topic, tempfile::TempDir) {
    use swage_storage::store::Storage;

    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::sqlite::SqliteStorage::in_memory().unwrap());
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Tools".into(),
            slug: "tools".into(),
        },
    )
    .await
    .unwrap();
    let tools = crate::startup::build_tool_dispatcher_with_browser(
        config,
        Arc::clone(&storage) as Arc<dyn Storage>,
        true,
    );
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config.clone(),
        tools,
        None,
        root.path().to_owned(),
    );
    state.skill_switches.switch_unrecorded(skills);
    (state, topic, root)
}

/// What an agent of an install set up as `config` is told of, with each of
/// `skills` switched as it says.
async fn told_of(config: swage_config::ResolvedConfig, skills: &[(&str, bool)]) -> Vec<String> {
    told_of_in(Audience::Person, config, skills).await
}

/// [`told_of`], in a session that works for `audience`.
async fn told_of_in(
    audience: Audience,
    config: swage_config::ResolvedConfig,
    skills: &[(&str, bool)],
) -> Vec<String> {
    use crate::turn::dispatcher::turn_offered_tools;

    let (state, topic, root) = install(&config, skills, MockProvider::new(Vec::new())).await;
    let settings = &config.runtime.tools.browser;
    let host = crate::browser::BrowserHost::new(crate::browser::BrowserConfig::from_tool_config(
        settings,
        root.path(),
    ));
    let browser = Arc::new(crate::browser::BrowserTurn::new(
        host,
        String::new(),
        settings,
    ));
    let answers = crate::question::SessionAnswers::default();
    let surface = session_tool_surface(
        &state,
        &config,
        "gateway",
        audience,
        None,
        Some(topic.id),
        None,
        None,
        &answers,
        Some(browser),
        None,
    )
    .await;
    let agent = swage_agent::AgentConfig::new("gateway");
    turn_offered_tools(&state, &config, &agent, &surface.registry, None, &answers)
        .names
        .into_iter()
        .collect()
}

fn allowing(tools: &[&str]) -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = tools.iter().map(|&tool| tool.into()).collect();
    config
}

/// Every agent in a conversation can ask the person something, whatever tools
/// it was given, until somebody switches that off. A helper or a worker cannot:
/// what it lacks, it puts to whoever gave it the work.
#[tokio::test(flavor = "multi_thread")]
async fn asking_the_person_takes_no_grant_and_can_be_switched_off() {
    let asks = swage_context::orientation::QUESTION_TOOL.to_owned();
    for (audience, offered) in [
        (Audience::Person, true),
        (Audience::Schedule, true),
        (Audience::Other, false),
    ] {
        for grants in [&["file_read"][..], &["*"]] {
            let told = told_of_in(audience, allowing(grants), &[]).await;
            assert!(told.contains(&"file_read".to_owned()));
            assert_eq!(
                told.contains(&asks),
                offered,
                "{audience:?} given {grants:?}"
            );
        }
    }
    let mut off = allowing(&["*"]);
    off.runtime.tools.permissions.deny = vec![asks.clone()];
    assert!(!told_of(off, &[]).await.contains(&asks));
}

/// A tool that would refuse every call is not in what a model is sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_cannot_work_here_is_not_offered() {
    let mut without = allowing(&["*"]);
    without.runtime.tools.python_execute.runtime_path = Some("/nowhere/python3".into());
    without.runtime.tools.browser.binary_path = Some("/nowhere/chromium".into());
    let told = told_of(without, &[]).await;
    let mut with = allowing(&["*"]);
    // Only whether it is there is looked at.
    with.runtime.tools.browser.binary_path =
        Some(std::env::current_exe().unwrap().display().to_string());
    with.runtime.tools.search = Some(
        serde_json::from_value(serde_json::json!({
            "provider_type": "searxng",
            "base_url": "http://localhost:8080",
        }))
        .unwrap(),
    );
    let set_up = told_of(with, &[]).await;
    for tool in ["web_search", "python_execute", "browser_navigate"] {
        assert!(!told.iter().any(|name| name == tool), "{tool}");
        assert!(set_up.iter().any(|name| name == tool), "{tool}");
    }
}

async fn first_request(
    config: &swage_config::ResolvedConfig,
    skills: &[(&str, bool)],
) -> swage_core::CompletionRequest {
    let (provider, request) = CapturingProvider::new(vec![StreamChunk::Done {
        finish_reason: None,
    }]);
    let (state, topic, _root) = install(config, skills, provider).await;
    let session = new_session(topic.id);
    let session = state.storage.create_session(session).await.unwrap();
    let thread = NewThread {
        session_id: session.id,
        agent_id: session.agent_id.clone(),
    };
    ThreadStore::create(state.storage.as_ref(), thread)
        .await
        .unwrap();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("hello"),
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    request.lock().unwrap().take().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_conversation_leaves_room_for_work_in_a_32k_window() {
    use swage_context::tokeniser::Tokeniser;

    let config = swage_config::ResolvedConfig::default();
    let first = first_request(&config, &[("email", true)]).await;
    let tokeniser = crate::turn::assembly_tokeniser(&config);
    let tokens = tokeniser.count_messages(&first.messages)
        + tokeniser.count_text(&serde_json::to_string(&first.tool_definitions).unwrap());
    assert!(tokens <= 10000, "New conversation takes {tokens} tokens");
}

/// The tools in the first request of a new session, and every text of it: the
/// instructions, and what each tool says of itself and its parameters.
async fn opening(
    config: swage_config::ResolvedConfig,
    skills: &[(&str, bool)],
) -> (Vec<serde_json::Value>, Vec<String>) {
    fn texts(value: &serde_json::Value, found: &mut Vec<String>) {
        match value {
            serde_json::Value::String(text) => found.push(text.clone()),
            serde_json::Value::Array(items) => items.iter().for_each(|item| texts(item, found)),
            serde_json::Value::Object(fields) => {
                for (name, field) in fields {
                    found.push(name.clone());
                    texts(field, found);
                }
            }
            _ => {}
        }
    }
    let request = first_request(&config, skills).await;
    let mut said = Vec::new();
    texts(&serde_json::to_value(&request).unwrap(), &mut said);
    (request.tool_definitions, said)
}

fn offer_full_list(config: &mut swage_config::ResolvedConfig) {
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_TOOL_OFFER.into(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("in-full".into()),
        },
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_can_still_ask_for_the_full_list() {
    let mut config = allowing(&["*"]);
    offer_full_list(&mut config);
    let (tools, _) = opening(config, &[("workflow-authoring", false)]).await;
    let present = |name: &str| tools.iter().any(|tool| tool["name"] == name);
    assert!(present("schedule") && present("workflow_scripts"));
    assert!(!present("tool_call") && !present("tool_help") && !present("tool_search"));
}

/// Nothing a new session is sent sends the model to a tool that is left out:
/// whether the model sees a full definition or a short listing.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_in_an_opening_names_a_tool_left_out_of_it() {
    let groups: [&[&str]; 3] = [
        &["web_search"],
        &["python_execute"],
        &[
            "browser_navigate",
            "browser_snapshot",
            "browser_act",
            "browser_hand_over",
        ],
    ];
    let opening_without = async |left_out: &[usize]| {
        let mut config = swage_config::ResolvedConfig::default();
        let tools = &mut config.runtime.tools;
        if !left_out.contains(&0) {
            tools.search = Some(
                serde_json::from_value(serde_json::json!({
                    "provider_type": "searxng",
                    "base_url": "http://localhost:8080",
                }))
                .unwrap(),
            );
        }
        if left_out.contains(&1) {
            tools.python_execute.runtime_path = Some("/nowhere/python3".into());
        }
        // Only whether it is there is looked at.
        tools.browser.binary_path = Some(if left_out.contains(&2) {
            "/nowhere/chromium".into()
        } else {
            std::env::current_exe().unwrap().display().to_string()
        });
        Box::pin(opening(config, &[("email", true)])).await
    };
    let mut wrong = Vec::new();
    for left_out in [&[][..], &[0], &[1], &[2], &[0, 1, 2]] {
        let (tools, said) = opening_without(left_out).await;
        for (index, group) in groups.iter().enumerate() {
            let is_left_out = left_out.contains(&index);
            for tool in *group {
                let is_listed = tools.iter().any(|listed| listed["name"] == *tool)
                    || said.iter().any(|text| {
                        text.split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                            .any(|word| word == *tool)
                    });
                assert_eq!(is_listed, !is_left_out, "{tool}, {left_out:?}");
            }
            if !is_left_out {
                continue;
            }
            let names = group.iter().map(|tool| format!(r"\b{tool}\b"));
            let names = names.chain((index == 2).then(|| r"\bbrowser_\*".to_owned()));
            let names = regex::Regex::new(&names.collect::<Vec<_>>().join("|")).unwrap();
            for text in &said {
                let paragraphs = text.split("\n\n").filter(|text| names.is_match(text));
                wrong.extend(paragraphs.map(|text| format!("without {left_out:?}: {text}")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n---\n"));
}

/// A catalogue or another tool can point to a specialist even when the
/// broader tool's own guidance is correct. Check the whole first request.
#[tokio::test(flavor = "multi_thread")]
async fn model_and_effort_choices_in_the_opening_follow_the_available_tools() {
    for grants in [
        &[][..],
        &["model_provider"],
        &["session_effort"],
        &["model_provider", "session_effort"],
    ] {
        let mut allowed = vec!["conversation", "settings", "model_list"];
        allowed.extend_from_slice(grants);
        let mut config = allowing(&allowed);
        config.runtime.tools.permissions.deny.clear();
        let (tools, texts) = Box::pin(opening(config, &[])).await;
        let offered = |name: &str| tools.iter().find(|tool| tool["name"] == name);
        for name in &allowed {
            assert!(offered(name).is_some(), "missing {name} with {allowed:?}");
        }
        for (tool, operation) in [
            ("conversation", "set_conversation_effort"),
            ("settings", "change_settings"),
        ] {
            let actions = &offered(tool).unwrap()["parameters"]["properties"]["operation"]["enum"];
            assert!(actions.as_array().unwrap().iter().any(|op| op == operation));
        }
        for name in [
            "model_provider",
            "session_effort",
            "security_settings",
            "plugin_settings",
            "plugin_package",
        ] {
            if !grants.contains(&name) {
                assert!(offered(name).is_none());
                for text in &texts {
                    assert!(
                        !text.contains(name),
                        "with {allowed:?}, found {name} in {text}"
                    );
                }
            }
        }
    }
}

/// The same rule applies when other tools and skills are offered by default.
#[tokio::test(flavor = "multi_thread")]
async fn a_wildcard_opening_omits_denied_model_and_effort_tools() {
    let mut config = allowing(&["*"]);
    let denied = ["model_provider", "session_effort"];
    config.runtime.tools.permissions.deny = denied.map(str::to_owned).to_vec();
    let (_, catalogue) = Box::pin(opening(config.clone(), &[("email", true)])).await;
    offer_full_list(&mut config);
    let (tools, texts) = opening(config, &[("email", true)]).await;
    for name in ["settings", "conversation", "model_list", "agent_definition"] {
        assert!(tools.iter().any(|tool| tool["name"] == name));
    }
    for name in denied {
        assert!(
            !texts
                .iter()
                .chain(&catalogue)
                .any(|text| text.contains(name)),
            "{name}"
        );
    }
}

/// What a tool says of two others goes by each of them: with one of the two,
/// it does not name the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_speaks_of_two_others_names_neither_that_is_missing() {
    for (tool, others) in [
        ("shell", ["file_edit", "file_write"]),
        (
            "remembered_answer",
            ["pending_question", "security_settings"],
        ),
    ] {
        for (present, missing) in [(0, Some(1)), (1, Some(0)), (0, None)] {
            let mut allowed = vec![tool, others[present]];
            if missing.is_none() {
                allowed.push(others[1]);
            }
            let (tools, _) = Box::pin(opening(allowing(&allowed), &[])).await;
            let described = tools.iter().find(|told| told["name"] == tool).unwrap();
            let says = |other: &str| described["description"].as_str().unwrap().contains(other);
            match missing {
                Some(missing) => assert!(!says(others[missing]), "{allowed:?}: {described}"),
                None => assert!(others.into_iter().all(says), "{allowed:?}: {described}"),
            }
        }
    }
}

/// A browser or a Python that is there and may not be run is as good as none.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_whose_program_may_not_be_run_is_not_offered() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let browser = root.path().join("chromium");
    let python = root.path().join("python/bin/python3");
    std::fs::create_dir_all(root.path().join("python/lib")).unwrap();
    std::fs::create_dir(python.parent().unwrap()).unwrap();
    for (mode, is_offered) in [(0o644, false), (0o755, true)] {
        for program in [&browser, &python] {
            std::fs::write(program, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(program, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let mut config = allowing(&["*"]);
        config.runtime.tools.browser.binary_path = Some(browser.display().to_string());
        config.runtime.tools.python_execute.runtime_path =
            Some(root.path().join("python").display().to_string());
        let told = told_of(config, &[]).await;
        for tool in [
            "browser_navigate",
            "browser_snapshot",
            "browser_act",
            "browser_hand_over",
            "python_execute",
        ] {
            assert_eq!(told.iter().any(|name| name == tool), is_offered, "{tool}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_tools_follow_grants_with_or_without_the_guide() {
    for on in [false, true] {
        let tools = told_of(allowing(&["*"]), &[("workflow-authoring", on)]).await;
        let names = tools
            .iter()
            .map(String::as_str)
            .filter(|n| n.starts_with("workflow") || *n == "run_event_post")
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "workflow_control",
                "workflow_inspect",
                "workflow_run",
                "workflow_scripts"
            ]
        );
    }
    let (tools, _) = opening(
        allowing(&["workflow_list", "workflow_hold"]),
        &[("workflow-authoring", false)],
    )
    .await;
    let schema =
        |name: &str| &tools.iter().find(|t| t["name"] == name).unwrap()["parameters"]["properties"];
    assert_eq!(
        schema("workflow_scripts")["action"]["enum"],
        serde_json::json!(["list"])
    );
    assert_eq!(
        schema("workflow_control")["action"]["enum"],
        serde_json::json!(["answer"])
    );
    assert_eq!(
        schema("workflow_inspect")["view"]["enum"],
        serde_json::json!(["questions"])
    );
    assert!(schema("workflow_control").get("for_person").is_none());
    assert!(schema("workflow_scripts").get("source").is_none());
}

/// What a call may name as its needs is long, and the same for every tool that
/// takes it, so one of those a request lists explains it and each of the
/// others says which.
#[test]
fn what_a_call_may_need_is_explained_once_in_a_request() {
    use swage_tool::permission::PermissionConfig;

    const OF_A_TOOL: &str = "/properties/needs/description";
    let config = swage_config::ResolvedConfig::default();
    let tools =
        crate::startup::workspace_tools(&config, crate::tool::shell::ShellEnvironment::Constructed);
    let explanation = |parameters: &serde_json::Value| {
        let said = parameters.pointer(OF_A_TOOL)?.as_str()?;
        Some(said.to_owned())
    };
    let taking_needs: Vec<(String, String)> = tools
        .iter()
        .filter_map(|tool| Some((tool.name().to_owned(), explanation(&tool.parameters())?)))
        .collect();
    let explained = |allowed: &[&str], also_listed: &[&str]| -> Vec<(String, String)> {
        ToolDispatcher::new(
            Arc::clone(ToolDispatcher::allow_all(tools.clone()).registry()),
            PermissionConfig {
                allow: allowed.iter().map(|&name| name.into()).collect(),
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        )
        .definitions_beside(|name| also_listed.contains(&name))
        .iter()
        .filter_map(|definition| {
            Some((
                definition["name"].as_str()?.to_owned(),
                explanation(&definition["parameters"])?,
            ))
        })
        .collect()
    };

    // Down to each kind of thing that a call can name.
    let kinds = [
        "folder:/srv/data",
        "folder.read:/srv/data",
        "site:example.org",
        "service:/run/a.sock",
        "tool:shell",
        "login:mail",
        "unconfined",
    ];
    for (tool, in_full) in &taking_needs {
        for kind in kinds {
            assert!(kind.parse::<Resource>().is_ok(), "{kind}");
            let name = kind.split_inclusive(':').next().unwrap();
            assert!(in_full.contains(name), "{tool}: {name}");
        }
    }

    // One listed tool explains it, and the others lead to that one.
    let names: Vec<&str> = taking_needs.iter().map(|(name, _)| name.as_str()).collect();
    for allowed in [
        &names[..],
        &["shell", "file_edit"],
        &["file_edit", "file_write"],
    ] {
        let said = explained(allowed, &[]);
        let (full, short): (Vec<_>, Vec<_>) =
            said.iter().partition(|entry| taking_needs.contains(entry));
        assert_eq!(full.len(), 1, "{allowed:?}: {said:?}");
        for (tool, said) in short {
            assert!(said.contains(&full[0].0), "{tool}: {said}");
        }

        // A tool taken later explains it again or leads to one that does.
        let carrier = full[0].0.as_str();
        let later: Vec<&str> = names
            .iter()
            .copied()
            .filter(|&name| name != carrier)
            .collect();
        let said = explained(&later, &[carrier]);
        let (full, short): (Vec<_>, Vec<_>) =
            said.iter().partition(|entry| taking_needs.contains(entry));
        for (tool, said) in short {
            let mut explaining = full.iter().map(|(name, _)| name.as_str()).chain([carrier]);
            assert!(explaining.any(|name| said.contains(name)), "{tool}: {said}");
        }
    }
}

/// A turn on a model that takes no tools is offered none, so the context
/// it assembles names none either.
#[tokio::test]
async fn a_model_that_takes_no_tools_is_offered_none() {
    use crate::tool::memory::MEMORY_READ_TOOL;
    use crate::turn::dispatcher::turn_offered_tools;

    let (state, _session_id, _captured) =
        make_state_offering_memory_read(&["*"], &[], None, None).await;
    let agent_config = swage_agent::AgentConfig::new("gateway");
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = vec!["*".into()];
    config.models.default = "local".into();
    config.models.entries.insert(
        "local".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: "local-model".into(),
            listed: swage_config::ListedCapabilities {
                supports_tools: Some(false),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let config = crate::test_support::with_mock_provider_entries(config);
    let no_answers = crate::question::SessionAnswers::default();
    let dispatcher = state.active_tool_dispatcher();
    let registry = dispatcher
        .registry()
        .for_agent(&agent_config.agent_id, Audience::Person);

    let offered = turn_offered_tools(&state, &config, &agent_config, &registry, None, &no_answers);

    assert!(!offered.is_offered(MEMORY_READ_TOOL));
    assert!(offered.names.is_empty());
}

// -----------------------------------------------------------------------

struct ContextCaptureTool {
    captured: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
}

#[async_trait::async_trait]
impl crate::tool::Tool for ContextCaptureTool {
    fn name(&self) -> &str {
        "capture_context"
    }
    fn description(&self) -> &str {
        "Captures the working_directory from the tool context"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        *self.captured.lock().unwrap() = Some(ctx.working_directory().to_path_buf());
        Ok(serde_json::json!({"output": "captured"}))
    }
}

#[tokio::test]
async fn process_turn_passes_tool_context_to_tools() {
    let captured = Arc::new(std::sync::Mutex::new(None));
    let capture_tool = Arc::new(ContextCaptureTool {
        captured: Arc::clone(&captured),
    });

    let (storage, session_id) = make_storage_with_session().await;

    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "cc_1".into(),
            name: "capture_context".into(),
            arguments: serde_json::json!({}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let provider = Arc::new(MultiRoundMockProvider::new(vec![round_1, round_2]));

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        provider as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![capture_tool as Arc<dyn crate::tool::Tool>]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("capture"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let working_dir = captured
        .lock()
        .unwrap()
        .take()
        .expect("ToolContext should have been passed during tool execution");

    assert!(
        working_dir.is_absolute(),
        "working_directory should be absolute: {working_dir:?}"
    );
}

#[tokio::test]
async fn process_turn_uses_hot_swapped_runtime_tool_policy_for_next_turn() {
    let _guard = SwageHomeGuard::isolate();
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let mut runtime_config = swage_config::ResolvedConfig::default();
    runtime_config.runtime.tools.permissions.deny = vec!["file_read".to_string()];
    state.replace_runtime(
        runtime_config,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkspaceGatedReadTool) as Arc<dyn crate::tool::Tool>
        ]),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let request = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider should receive the new-turn request");
    assert!(
        request.tool_definitions.is_empty(),
        "hot-applied deny policy should hide file_read from the next turn"
    );
}

#[tokio::test]
async fn process_turn_stream_request_includes_registered_tool_definitions() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkingDirReadTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let req = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider request should be captured");
    assert_eq!(req.tool_definitions.len(), 1);
    assert_eq!(req.tool_definitions[0]["name"], "working_dir_read");
}

#[tokio::test]
async fn process_turn_stream_request_inherits_global_permissions_without_workspace_grants() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkspaceGatedReadTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let req = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider request should be captured");
    assert_eq!(req.tool_definitions.len(), 1);
    assert_eq!(req.tool_definitions[0]["name"], "file_read");
}

// -----------------------------------------------------------------------
// ToolContext propagation tests
// -----------------------------------------------------------------------

struct WorkspaceGatedReadTool;

#[async_trait::async_trait]
impl crate::tool::Tool for WorkspaceGatedReadTool {
    fn name(&self) -> &str {
        "file_read"
    }
    fn description(&self) -> &str {
        "Represents a workspace-read tool in agent-facing schema tests"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }
    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        Ok(serde_json::json!({}))
    }
}

#[tokio::test]
async fn tool_context_working_directory_is_passed_during_tool_execution() {
    let storage = Arc::new(MockStorage::new());
    let topic = TopicStore::create(
        &*storage,
        NewTopic {
            name: "my-topic".to_string(),
            slug: "my-topic".into(),
        },
    )
    .await
    .expect("create topic");

    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("thread");

    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "ctx-check".into(),
            name: "working_dir_read".into(),
            arguments: serde_json::json!({}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let provider = Arc::new(MultiRoundMockProvider::new(vec![round_1, round_2]));

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        provider as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkingDirReadTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Check context".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    let tool_calls = state
        .storage
        .list_tool_calls_by_turn(turns[0].id)
        .await
        .unwrap();
    assert_eq!(tool_calls.len(), 1);
    // The agent stores the full JSON-serialised tool output.
    let result = tool_calls[0].result.as_deref().unwrap_or("");
    let result_json: serde_json::Value =
        serde_json::from_str(result).expect("tool result should be valid JSON");
    let path_str = result_json["output"]
        .as_str()
        .expect("output field should be a string");
    assert!(
        std::path::Path::new(path_str).is_absolute(),
        "working_directory should be an absolute path, got: {path_str}"
    );
}

async fn discovery_turn<const N: usize>(
    config: swage_config::ResolvedConfig,
    calls: [(&str, serde_json::Value); N],
    prompts: &[&str],
) -> (
    Vec<swage_core::CompletionRequest>,
    Vec<(bool, serde_json::Value)>,
) {
    use crate::test_support::CapturingMultiRoundProvider;
    use serde_json::{Value, json};
    use swage_core::ToolReplayPart;

    let call_count = calls.len();
    let mut rounds = calls
        .into_iter()
        .enumerate()
        .map(|(i, (name, arguments))| {
            vec![
                StreamChunk::ToolUse {
                    call_id: format!("c{i}"),
                    name: name.into(),
                    arguments,
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]
        })
        .collect::<Vec<_>>();
    for _ in prompts {
        rounds.push(vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]);
    }
    let (provider, requests) = CapturingMultiRoundProvider::new(rounds);
    let (state, topic, _root) = install(&config, &[("workflow-authoring", false)], provider).await;
    let session = state
        .storage
        .create_session(new_session(topic.id))
        .await
        .unwrap();
    ThreadStore::create(
        state.storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    for &prompt in prompts {
        process_turn(
            &state,
            session.id,
            None,
            TurnInput::from(prompt),
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
    }
    let requests = std::mem::take(&mut *requests.lock().unwrap());
    let results = requests[call_count]
        .messages
        .iter()
        .filter_map(|message| message.tool_replay())
        .flatten()
        .filter_map(|part| match part {
            ToolReplayPart::ToolResult {
                content, is_error, ..
            } => Some((
                *is_error,
                serde_json::from_str::<Value>(content).unwrap_or_else(|_| json!(content)),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), call_count, "{results:?}");
    (requests, results)
}

#[tokio::test(flavor = "multi_thread")]
async fn discovery_starts_small_and_reaches_the_real_tool_after_a_bad_call() {
    use serde_json::json;
    let mut config = allowing(&["*"]);
    config.runtime.tools.permissions.deny = vec!["file_edit".to_owned()];
    let calls = [
        (
            "tool_search",
            json!({"query":"standing schedules","kind":"tool"}),
        ),
        ("tool_help", json!({"tool":"schedule"})),
        ("tool_help", json!({"tool":"schedule","operation":"list"})),
        ("tool_call", json!({"arguments":{}})),
        ("tool_call", json!({"tool":"schedule","arguments":"broken"})),
        (
            "tool_call",
            json!({"tool":"mcp__session__schedule","arguments":"{\"action\":\"list\"}"}),
        ),
        ("tool_search", json!({"query":"workflow_scripts"})),
        ("tool_search", json!({"query":"research","kind":"skill"})),
        ("tool_search", json!({"query":"file_edit","kind":"tool"})),
        ("tool_help", json!({"tool":"file_edit"})),
        (
            "tool_help",
            json!({"tool":"topic","operation":"create_topic"}),
        ),
        ("tool_help", json!({"tool":"schedule","whole":true})),
    ];
    let (requests, results) =
        discovery_turn(config, calls, &["List my schedules.", "Thanks."]).await;
    let first = &requests[0];
    assert!(
        first
            .tool_definitions
            .iter()
            .all(|tool| tool["name"] != "schedule")
    );
    assert!(
        first
            .tool_definitions
            .iter()
            .any(|tool| tool["name"] == "skill_activate")
    );
    for request in requests.iter().skip(1) {
        assert_eq!(request.tool_definitions, first.tool_definitions);
    }
    assert_eq!(
        results[0].1["matches"][0]["name"], "schedule",
        "{:?}",
        results[0]
    );
    assert!(
        results[1].1["operations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|operation| operation["name"] == "list")
    );
    let fields = &results[2].1["arguments_schema"]["properties"];
    assert_eq!(fields["action"]["enum"], json!(["list"]));
    assert!(fields.get("cron").is_none());
    assert!(results[3].0 && results[4].0);
    assert!(!results[5].0, "{:?}", results[5]);
    assert_eq!(results[6].1["matches"][0]["name"], "workflow_scripts");
    assert_eq!(results[7].1["matches"][0]["kind"], "skill");
    assert_eq!(results[7].1["matches"][0]["name"], "research");
    let matches = results[8].1["matches"].as_array().unwrap();
    assert!(matches.iter().all(|tool| tool["name"] != "file_edit"));
    assert!(results[9].0);
    let create = jsonschema::validator_for(&results[10].1["arguments_schema"]).unwrap();
    assert!(create.is_valid(&json!({"operation":"create_topic","body":{"name":"Work"}})));
    assert!(!create.is_valid(&json!({"operation":"create_topic"})));
    assert!(!create.is_valid(&json!({"operation":"delete_topic","body":{"name":"Work"}})));
    assert!(
        results[11].1["arguments_schema"]["properties"]
            .get("cron")
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn discovery_uses_current_workflow_and_surface_names_throughout() {
    use serde_json::json;

    let request = first_request(&allowing(&["*"]), &[("workflow-authoring", false)]).await;
    let opening = crate::test_support::system_text(&request);
    let (registry, ctx, _root) = discovery_session().await;
    let search = registry.called("tool_search").unwrap();
    let help = registry.called("tool_help").unwrap();
    for name in [
        "workflow_control",
        "workflow_scripts",
        "workflow_inspect",
        "workflow_run",
        "surface_write",
        "surface_read",
        "surface_library",
    ] {
        assert!(opening.contains(name), "{name}: {opening}");
        let found = search
            .execute(json!({"query":name,"kind":"tool"}), &ctx)
            .await
            .unwrap();
        assert_eq!(found["matches"][0]["name"], name);
        let definition = help
            .execute(json!({"tool":name,"whole":true}), &ctx)
            .await
            .unwrap();
        if let Some(actions) =
            definition["arguments_schema"]["properties"]["action"]["enum"].as_array()
        {
            for action in actions {
                let answer = help
                    .execute(json!({"tool":name,"operation":action}), &ctx)
                    .await
                    .unwrap();
                let schema = &answer["arguments_schema"];
                assert_eq!(schema["properties"]["action"]["enum"], json!([action]));
                jsonschema::validator_for(schema).unwrap();
            }
        }
    }
    let request = serde_json::to_string(&request).unwrap();
    for old in [
        "workflow_list",
        "workflow_save",
        "workflow_hold",
        "workflow_run_status",
        "workflow_run_account",
        "workflow_question",
        "run_event_post",
    ] {
        assert!(!request.contains(old), "{old}");
        let found = search
            .execute(json!({"query":old,"kind":"tool"}), &ctx)
            .await
            .unwrap();
        assert!(
            found["matches"]
                .as_array()
                .unwrap()
                .iter()
                .all(|hit| hit["name"] != old)
        );
    }
}

async fn discovery_session() -> (
    swage_tool::registry::ToolRegistry,
    crate::tool_executor::GatewayToolContext,
    tempfile::TempDir,
) {
    use swage_tool::context::MockToolContext;

    let (state, topic, root) = install(&allowing(&["*"]), &[], MockProvider::new(vec![])).await;
    let session = state
        .storage
        .create_session(new_session(topic.id))
        .await
        .unwrap();
    let ctx = crate::tool_executor::GatewayToolContext::new(
        &MockToolContext::new("gateway", session.id.to_string()),
        mpsc::unbounded_channel().0,
        state.storage.clone(),
    )
    .with_app_state(Some(state.clone()));
    let view = state.active_tool_dispatcher();
    let mut registry = view.registry().withholding(&[]);
    crate::turn::discovery::register(&mut registry, view).unwrap();
    (registry, ctx, root)
}

#[tokio::test(flavor = "multi_thread")]
async fn discovery_resource_help_allows_inspection_before_execution_arguments_are_known() {
    use serde_json::json;

    let (registry, ctx, _root) = discovery_session().await;
    let help = registry.called("tool_help").unwrap();
    for (tool, operation, mut call, needs_arguments) in [
        (
            "topic",
            "create_topic",
            json!({"body":{"name":"Work"}}),
            true,
        ),
        (
            "topic",
            "get_topic",
            json!({"path":{"id":Uuid::new_v4()}}),
            true,
        ),
        (
            "topic",
            "update_topic",
            json!({"path":{"id":Uuid::new_v4()},"body":{"name":"Work"}}),
            true,
        ),
        (
            "conversation",
            "search_conversations",
            json!({"query":{"text":"work"}}),
            true,
        ),
        ("conversation", "create_conversation", json!({}), false),
        ("topic", "list_directories", json!({}), false),
        ("topic", "list_topics", json!({}), false),
    ] {
        let answer = help
            .execute(json!({"tool":tool,"operation":operation}), &ctx)
            .await
            .unwrap();
        let validator = jsonschema::validator_for(&answer["arguments_schema"]).unwrap();
        let inspect = json!({"operation":operation,"explain":true});
        assert!(validator.is_valid(&inspect), "{operation}");
        let explained = registry
            .called(tool)
            .unwrap()
            .execute(inspect, &ctx)
            .await
            .unwrap();
        assert_eq!(explained["operation"], operation);
        assert!(!validator.is_valid(&json!({"explain":true})));
        assert!(!validator.is_valid(&json!({"operation":"unknown","explain":true})));
        for bare in [
            json!({"operation":operation}),
            json!({"operation":operation,"explain":false}),
        ] {
            assert_eq!(validator.is_valid(&bare), !needs_arguments, "{operation}");
        }
        call["operation"] = json!(operation);
        assert!(validator.is_valid(&call), "{operation}");
        if needs_arguments {
            for key in ["path", "query", "body"] {
                if call.get(key).is_some() {
                    let mut incomplete = call.clone();
                    incomplete.as_object_mut().unwrap().remove(key);
                    assert!(!validator.is_valid(&incomplete), "{operation} {key}");
                    incomplete[key] = json!({});
                    if operation != "update_topic" || key != "body" {
                        assert!(!validator.is_valid(&incomplete), "{operation} {key}");
                    }
                    incomplete["explain"] = json!(true);
                    assert!(validator.is_valid(&incomplete), "{operation} {key}");
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn discovery_help_gives_just_the_fields_the_operation_takes() {
    use serde_json::json;

    let (registry, ctx, _root) = discovery_session().await;
    let help = registry.called("tool_help").unwrap();
    for (tool, operation, fields, needed) in [
        ("login", "list", "action", "action"),
        (
            "login",
            "ask",
            "action name purpose kind username site",
            "action name purpose",
        ),
        (
            "agent_definition",
            "clear_default",
            "action scope",
            "action",
        ),
        (
            "agent_definition",
            "set_default",
            "action id scope",
            "action id",
        ),
        ("agent_definition", "delete", "action id scope", "action id"),
        ("agent_definition", "list", "action scope", "action"),
        ("task_definition", "delete", "action id", "action id"),
        ("task_definition", "list", "action", "action"),
        ("session_values", "remove", "action name", "action name"),
        (
            "session_values",
            "set",
            "action name value",
            "action name value",
        ),
        (
            "workflow_scripts",
            "save",
            "action name source description",
            "action name source",
        ),
        (
            "workflow_scripts",
            "update",
            "action name source description",
            "action name",
        ),
        (
            "surface_write",
            "create",
            "action title session_id",
            "action title",
        ),
        (
            "surface_write",
            "edit",
            "action surface_id surface_name session_id module_id expected_revision old_text new_text",
            "action module_id expected_revision old_text new_text",
        ),
        ("surface_library", "list", "action tag", "action"),
        (
            "surface_library",
            "add",
            "action entry_id title session_id",
            "action entry_id",
        ),
        (
            "workflow_control",
            "post_event",
            "action run_id kind payload",
            "action run_id kind payload",
        ),
        ("workflow_scripts", "list", "action", "action"),
        (
            "workflow_control",
            "answer",
            "action question_id verdict note fields",
            "action question_id verdict",
        ),
        (
            "knowledge_curate_orientation",
            "retire",
            "operation card_id",
            "operation card_id",
        ),
        (
            "knowledge_curate_orientation",
            "supersede",
            "operation card_id replacement_card_id",
            "operation card_id replacement_card_id",
        ),
        (
            "knowledge_curate_orientation",
            "author",
            "operation title content observation_ids",
            "operation title content observation_ids",
        ),
        ("schedule", "list", "action", "action"),
        (
            "schedule",
            "pause",
            "action schedule_id",
            "action schedule_id",
        ),
        (
            "schedule",
            "send_again",
            "action schedule_id run_id destination",
            "action schedule_id run_id",
        ),
        (
            "plugin_package",
            "install",
            "action source_path topic_id scope",
            "action source_path",
        ),
        (
            "plugin_settings",
            "read",
            "action plugin section key",
            "action plugin section",
        ),
        ("plugin_package", "list", "action", "action"),
        ("session_effort", "read", "action", "action"),
        ("plugin_settings", "list", "action", "action"),
        ("model_provider", "list", "action", "action"),
    ] {
        let result = help
            .execute(json!({"tool": tool, "operation": operation}), &ctx)
            .await
            .unwrap();
        let schema = &result["arguments_schema"];
        let actual = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            actual,
            fields.split_whitespace().collect(),
            "{tool} {operation}"
        );
        let required = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            required,
            needed.split_whitespace().collect(),
            "{tool} {operation}"
        );
        jsonschema::validator_for(schema).unwrap();
    }

    // The help for run history must accept both an initial read and a
    // smaller continuation, without offering to send another delivery.
    let history = help
        .execute(json!({"tool":"schedule","operation":"runs"}), &ctx)
        .await
        .unwrap();
    let schema = &history["arguments_schema"];
    let validator = jsonschema::validator_for(schema).unwrap();
    let mut request = json!({"action":"runs","schedule_id":"fdf9915a-1b59-4dfe-a3b1-03d1147a8034"});
    assert!(validator.is_valid(&request));
    request["page"] = json!({"cursor":"place","max_output_bytes":200});
    assert!(validator.is_valid(&request));
    assert!(!validator.is_valid(&json!({"action":"runs"})));
    assert!(schema["properties"].get("destination").is_none());
    assert!(schema["properties"].get("run_id").is_none());

    // Narrowing reads and deletions must leave writes complete.
    for (tool, operation, call) in [
        (
            "login",
            "ask",
            json!({"action":"ask","name":"Account","purpose":"Test","site":"https://example.org"}),
        ),
        (
            "workflow_control",
            "answer",
            json!({"action":"answer","question_id":"hold:abc","verdict":"confirmed","note":"yes"}),
        ),
        (
            "schedule",
            "create",
            json!({"action":"create","message":"Work","timing":"cron","cron":"0 10 * * *","session":"fresh","agent_id":"a","runs_need":[]}),
        ),
        (
            "schedule",
            "update",
            json!({"action":"update","schedule_id":"s","timing":"every","every":"5m","remove_script":true,"gate_action":"clear"}),
        ),
        (
            "agent_definition",
            "create",
            json!({"action":"create","id":"a","display_name":"A","description":"A","instructions":"Work","scope":"topic","tool_permissions":null}),
        ),
        (
            "agent_definition",
            "update",
            json!({"action":"update","id":"a","output_schema":{}}),
        ),
        (
            "task_definition",
            "upsert",
            json!({"action":"upsert","id":"a","instructions":"Work","output_max_retries":1}),
        ),
        (
            "workflow_scripts",
            "update",
            json!({"action":"update","name":"plan","description":"Plan"}),
        ),
    ] {
        let result = help
            .execute(json!({"tool":tool, "operation":operation}), &ctx)
            .await
            .unwrap();
        if tool == "schedule" {
            let fields = &result["arguments_schema"]["properties"];
            for key in [
                "at",
                "every",
                "cron",
                "routing",
                "script",
                "message",
                "timing",
                "runs_need",
            ] {
                assert!(fields.get(key).is_some(), "{operation} needs {key}");
            }
            assert_eq!(fields.get("agent_id").is_some(), operation == "create");
            assert_eq!(fields.get("remove_script").is_some(), operation == "update");
            assert!(fields.get("destination").is_none());
        }
        let whole = help
            .execute(json!({"tool":tool, "whole":true}), &ctx)
            .await
            .unwrap();
        for schema in [&result["arguments_schema"], &whole["arguments_schema"]] {
            let validator = jsonschema::validator_for(schema).unwrap();
            assert!(validator.is_valid(&call), "{tool} {operation}");
            let incomplete = match tool {
                "workflow_scripts" => json!({"action":"update","name":"plan"}),
                "login" => json!({"action":"ask","name":"Account"}),
                "workflow_control" => json!({"action":"answer","question_id":"hold:abc"}),
                "task_definition" => json!({"action":"upsert","id":"a"}),
                "schedule" if operation == "create" => {
                    json!({"action":"create","timing":"every","message":"Work"})
                }
                _ => json!({"action":operation}),
            };
            assert!(!validator.is_valid(&incomplete), "{tool} {operation}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn surface_tools_sent_to_the_provider_cover_only_the_granted_work() {
    let surface_offer = async |allowed: &[&str]| {
        let (tools, _) = opening(allowing(allowed), &[]).await;
        tools
            .into_iter()
            .filter(|tool| tool["name"].as_str().unwrap().starts_with("surface"))
            .map(|tool| {
                (
                    tool["name"].as_str().unwrap().to_string(),
                    tool["parameters"]["properties"].clone(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let read = surface_offer(&["surfaces-read"]).await;
    assert_eq!(read.len(), 2);
    assert!(read["surface_read"].get("resolved_notes").is_none());
    assert!(
        read.values()
            .all(|fields| fields.get("session_id").is_none())
    );
    assert_eq!(
        read["surface_library"]["action"]["enum"],
        serde_json::json!(["list", "add"])
    );
    let write = surface_offer(&["surfaces-write"]).await;
    assert_eq!(write.len(), 1);
    assert!(write["surface_write"].get("session_id").is_none());
    let actions = write["surface_write"]["action"]["enum"].as_array().unwrap();
    assert!(actions.iter().any(|a| a == "edit"));
    assert!(!actions.iter().any(|a| a == "restore" || a == "edit_note"));
    let full = surface_offer(&["surface"]).await;
    assert_eq!(full.len(), 3);
    assert!(!full.contains_key("surface"));
    assert!(
        full.values()
            .all(|fields| fields.get("session_id").is_some() && fields.get("operation").is_none())
    );
    assert!(full["surface_read"].get("resolved_notes").is_some());
    for (tool, action) in [
        ("surface_write", "restore_note"),
        ("surface_library", "open"),
        ("surface_library", "update"),
    ] {
        assert!(
            full[tool]["action"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a == action)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn denying_workflow_names_still_offers_the_event_grant() {
    let mut config = allowing(&["run_event_post", "workflow_hold"]);
    config.runtime.tools.permissions.deny = vec!["workflow_*".into()];
    let (tools, _) = opening(config, &[]).await;
    let control = tools
        .iter()
        .find(|t| t["name"] == "workflow_control")
        .unwrap();
    let properties = &control["parameters"]["properties"];
    assert!(
        properties["action"]["enum"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("post_event"))
    );
    assert!(properties.get("for_person").is_none());
    assert!(!tools.iter().any(|t| t["name"] == "workflow_inspect"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_separately_reviewed_read_keeps_the_questions_view_in_the_opening() {
    for reader in ["workflow_run_status", "workflow"] {
        let mut config = allowing(&["workflow_hold", reader]);
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple(reader.into())];
        let (tools, _) = Box::pin(opening(config, &[])).await;
        let inspect = tools
            .iter()
            .find(|t| t["name"] == "workflow_inspect")
            .unwrap();
        swage_tool::validation::validate_tool_schema(
            "workflow_inspect",
            &inspect["parameters"],
            &serde_json::json!({"view":"questions"}),
        )
        .unwrap();
        assert!(
            inspect["parameters"]["properties"]["view"]["enum"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("questions"))
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_opening_search_and_help_keep_each_reading_grant_separate() {
    use serde_json::json;

    let readings = [
        ("knowledge_search", "knowledge_search", json!(["query"])),
        ("knowledge_orient", "knowledge_search", json!(["search_in"])),
        ("docs_read", "reference_read", json!([])),
        ("material_read", "reference_read", json!(["reference"])),
        ("tool_result_read", "reference_read", json!(["reference"])),
    ];
    for (grant, name, required) in readings.iter().cloned() {
        // Search includes work the agent can ask for. Rule out the other
        // readings while keeping enough tools for the short opening.
        let mut config = allowing(&["*"]);
        config.runtime.tools.permissions.deny = readings
            .iter()
            .filter(|(other, ..)| *other != grant)
            .map(|(other, ..)| (*other).to_owned())
            .collect();
        let (requests, results) = discovery_turn(
            config,
            [
                ("tool_search", json!({"query":name,"kind":"tool"})),
                ("tool_help", json!({"tool":name})),
            ],
            &["Find out how to read this."],
        )
        .await;
        let request = &requests[0];
        let sent = |tool: &str| request.tool_definitions.iter().find(|d| d["name"] == tool);
        assert!(sent("tool_search").is_some(), "{grant}");
        if let Some(definition) = sent(name) {
            assert_eq!(definition["parameters"]["required"], required, "{grant}");
        } else {
            assert!(
                crate::test_support::system_text(request).contains(name),
                "{grant}"
            );
        }

        assert_eq!(results[0].1["matches"][0]["name"], name, "{grant}");
        let schema = &results[1].1["arguments_schema"];
        assert_eq!(schema["required"], required, "{grant}");
        assert_eq!(
            schema["properties"]["search_in"]["enum"],
            if grant == "knowledge_orient" {
                json!(["cards"])
            } else {
                json!(null)
            }
        );
        assert_eq!(
            schema.to_string().contains("full_result_ref"),
            grant == "tool_result_read"
        );
    }
}
