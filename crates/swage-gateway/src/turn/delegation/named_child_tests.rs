use swage_core::{ChatMessage, Role, StreamChunk};
use swage_protocol::client::question::{LocationAccess, RememberedFor};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewSession, NewThread, NewTurn, TurnState};
use swage_storage::store::{
    AgentDefinitionStore, AuditStore, ContextSnapshotStore, SessionStore, TaskDefinitionStore,
    ThreadStore, ToolCallStore, TopicStore, TurnStore,
};
use swage_tool::tool::Tool;

use super::test_support::{DelegationBoundsFixture, delegation_answer, delegation_bounds_state};
use super::*;

use crate::test_support::{
    CapturingMultiRoundProvider, SwageHomeGuard, echo_tool, make_state_with_session,
};
use crate::turn::test_support::{location_question, remember_for_test};

/// An agent given work is sent only tools that can work here, as the agent
/// that gave it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_is_not_sent_a_tool_that_cannot_work_here() {
    let _swage_home = SwageHomeGuard::isolate();
    for has_search in [false, true] {
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.enabled = false;
        if has_search {
            config.runtime.tools.search = Some(
                serde_json::from_value(serde_json::json!({
                    "provider_type": "searxng",
                    "base_url": "http://localhost:8080",
                }))
                .unwrap(),
            );
        }
        let fixture = delegation_bounds_state(vec![delegation_answer()], config).await;
        fixture
            .storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: "a".into(),
                topic_id: Some(fixture.topic),
                display_name: "Worker".into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: Some(serde_json::json!({
                    "allow": ["delegate", "web_search"],
                    "deny": [], "bundles": {}, "require_approval": []
                })),
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();
        GatewayDelegationHandler::unlimited_for_tests(fixture.state.clone())
            .handle_delegation(
                "a",
                "look into it",
                None,
                None,
                None,
                None,
                None,
                None,
                DispatchContextComposition::default(),
                "first",
                None,
                "root",
                fixture.parent_turn,
                fixture.topic,
                CancellationToken::new(),
                DelegateCompletionMode::Wait,
                false,
            )
            .await
            .expect("the child completes");
        let requests = fixture.captured.lock().unwrap();
        let is_sent = |name| {
            let tools = requests[0].tool_definitions.iter();
            tools.into_iter().any(|tool| tool["name"] == name)
        };
        assert!(is_sent("delegate"));
        assert_eq!(is_sent("web_search"), has_search);
    }
}

async fn assert_named_child_replay_accounts_for_reads(offered: bool, withheld_on_return: bool) {
    let _swage_home = SwageHomeGuard::isolate();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("delegate twice".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "reader".into(),
            topic_id: Some(topic.id),
            display_name: "Reader".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": if offered { vec!["echo", "tool_result_read"] } else { vec!["echo"] },
                "deny": [], "bundles": {}, "require_approval": []
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let done = || StreamChunk::Done {
        finish_reason: None,
    };
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "long-read".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "x".repeat(6500) + "READ-MARKER"}),
            },
            done(),
        ],
        vec![
            StreamChunk::Delta {
                content: "first complete".into(),
            },
            done(),
        ],
        vec![
            StreamChunk::Delta {
                content: "continued".into(),
            },
            done(),
        ],
    ]);
    let mut config = swage_config::ResolvedConfig::default();
    if withheld_on_return {
        config.models.default = "local".into();
        config.models.entries.insert(
            "local".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "reader".into(),
                ..Default::default()
            },
        );
        config.experimentation.enabled = true;
        config.experimentation.locations.insert(
            crate::experimentation::LOCATION_CONTEXT_OPENING.into(),
            swage_config::model::ExperimentLocationConfig {
                enabled: true,
                forced_variant: Some("built-each-turn".into()),
            },
        );
    }
    let state = AppState::for_test(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn Tool>,
            Arc::new(crate::tool::reference_read::ReferenceReadTool {
                max_output_bytes: 65536,
            }),
        ]),
        None,
    );
    let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());
    for call_id in ["first", "continue"] {
        if withheld_on_return && call_id == "continue" {
            let mut config = state.runtime_config.write().unwrap();
            // The child keeps its chosen model. A later capability check
            // still applies to that model.
            let provider = config.providers.entries["local"].clone();
            config.models.listings.record_check(
                "local",
                &provider,
                "reader",
                None,
                swage_config::CheckedCapabilities {
                    asked_over: Some(swage_config::OpenAiApi::ChatCompletions),
                    supports_tools: Some(swage_config::Checked {
                        answer: Some(false),
                        failed: false,
                        checked_at: chrono::Utc::now(),
                    }),
                    ..Default::default()
                },
                None,
            );
            let providers = config.providers.clone();
            config.models.serve(&providers);
            assert!(!config.session_model().unwrap().supports_tools.answer);
        }
        let outcome = handler
            .handle_delegation(
                "reader",
                "report what you read",
                None,
                None,
                None,
                None,
                None,
                Some("reader"),
                DispatchContextComposition::default(),
                call_id,
                None,
                "gateway",
                parent_turn.id,
                topic.id,
                CancellationToken::new(),
                DelegateCompletionMode::Wait,
                false,
            )
            .await
            .expect("named child completes");
        assert!(matches!(outcome, DelegationOutcome::Completed(_)));
    }
    let captured = captured.lock().unwrap();
    assert_eq!(
        captured.len(),
        3,
        "initial call, full result, and continuation"
    );
    let request = &captured[2];
    let offered = offered && !withheld_on_return;
    assert_eq!(
        request
            .tool_definitions
            .iter()
            .any(|tool| tool["name"] == "reference_read"),
        offered
    );
    let replay = request
        .messages
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .find_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult {
                call_id, content, ..
            } if call_id == "long-read" => Some(content),
            _ => None,
        })
        .expect("continued child receives earlier tool result");
    let envelope: serde_json::Value = serde_json::from_str(replay).unwrap();
    assert_eq!(envelope["truncated"], true);
    assert!(
        !envelope["preview"]
            .as_str()
            .unwrap()
            .contains("READ-MARKER")
    );
    assert!(captured[1].messages.iter().filter_map(ChatMessage::tool_replay).flatten().any(|part| matches!(
        part, swage_core::ToolReplayPart::ToolResult { content, .. } if content.contains("READ-MARKER")
    )), "the earlier turn received the whole result");
    let note = envelope["note"]
        .as_str()
        .expect("continued child receives an elision note");
    assert_eq!(
        note.contains("reference_read"),
        offered,
        "the note names the read tool only where the child is offered it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn named_child_replay_accounts_for_reads_with_retrieval() {
    assert_named_child_replay_accounts_for_reads(true, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn named_child_replay_accounts_for_reads_when_tools_are_withheld_on_return() {
    assert_named_child_replay_accounts_for_reads(true, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn named_child_replay_accounts_for_reads_without_retrieval() {
    assert_named_child_replay_accounts_for_reads(false, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_named_child_is_delegated_to_again_with_everything_it_was_told_before() {
    let _swage_home = SwageHomeGuard::isolate();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    let session = storage
        .create_session(NewSession {
            agent_id: "agent-a".into(),
            ..new_session(topic.id)
        })
        .await
        .expect("create parent session");
    let root_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "agent-a".into(),
        },
    )
    .await
    .expect("create parent thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: root_thread.id,
            agent_id: "agent-a".into(),
            state: TurnState::Processing,
            user_input: Some("delegate twice to the same child".into()),
            parent_turn_id: None,
        })
        .await
        .expect("create parent turn");
    for agent_id in ["agent-a", "agent-b", "agent-c"] {
        storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: agent_id.into(),
                topic_id: Some(topic.id),
                display_name: agent_id.into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: Some(serde_json::json!({
                    "allow": ["delegate"], "deny": [], "bundles": {},
                    "require_approval": []
                })),
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .expect("store agent definition");
    }
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "scouting".into(),
            instructions: "Report your findings.".into(),
            model_id: None,
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "the eastern approach is clear".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "as I said, the eastern approach".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "final scouting summary".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>
        ]),
        None,
    );
    let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());

    handler
        .handle_delegation(
            "agent-b",
            "scout the eastern approach",
            Some("scouting"),
            Some(
                serde_json::to_value(vec![ChatMessage::new(
                    Role::User,
                    "the bridge is unsafe after dusk",
                )])
                .expect("serialise transferred context"),
            ),
            None,
            None,
            None,
            Some("scout"),
            DispatchContextComposition::default(),
            "delegate-first",
            None,
            "agent-a",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("first delegation completes");

    let sessions_after_first = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list child sessions");
    assert_eq!(sessions_after_first.len(), 1);
    let child_session_id = sessions_after_first[0].id;
    let creation_draws = storage
        .list_audit_events_by_session(child_session_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.entity_id == crate::experimentation::LOCATION_TASK_PROMPT)
        .collect::<Vec<_>>();
    assert_eq!(
        creation_draws.len(),
        1,
        "the creation draw belongs to the child session"
    );
    let creation_turn =
        Uuid::parse_str(creation_draws[0].metadata["turn_id"].as_str().unwrap()).unwrap();
    assert_ne!(
        creation_turn, parent_turn.id,
        "the child's draw must not activate its parent turn"
    );
    let recorded_turn = storage.get_turn(creation_turn).await.unwrap().unwrap();
    let recorded_thread = ThreadStore::get(&*storage, recorded_turn.thread_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recorded_thread.session_id, child_session_id,
        "selection attribution uses an actual child turn"
    );
    let child_thread = storage
        .list_by_session(child_session_id)
        .await
        .expect("list child threads")
        .into_iter()
        .next()
        .expect("named child thread");
    for active_state in [
        TurnState::Pending,
        TurnState::Processing,
        TurnState::Delegating,
        TurnState::AwaitingApproval,
    ] {
        let active_turn = storage
            .create_turn(NewTurn {
                thread_id: child_thread.id,
                agent_id: "agent-b".into(),
                state: active_state.clone(),
                user_input: Some("simulated active detached task".into()),
                parent_turn_id: Some(parent_turn.id),
            })
            .await
            .expect("create active child turn");
        let concurrent = handler
            .handle_delegation(
                "agent-b",
                "must wait for the active turn",
                None,
                None,
                None,
                None,
                None,
                Some("scout"),
                DispatchContextComposition::default(),
                "delegate-concurrent",
                None,
                "agent-a",
                parent_turn.id,
                topic.id,
                CancellationToken::new(),
                DelegateCompletionMode::Wait,
                false,
            )
            .await;
        assert!(
            concurrent
                .err()
                .is_some_and(|error| error.to_string().contains("scout")),
            "a named child cannot begin another turn while {active_state}"
        );
        assert_eq!(
            captured_requests.lock().expect("captured requests").len(),
            1,
            "the {active_state} continuation is refused before provider dispatch"
        );
        storage
            .update_turn_state(active_turn.id, TurnState::Completed)
            .await
            .expect("settle simulated child turn");
    }

    handler
        .handle_delegation(
            "agent-b",
            "now report what you found",
            Some("must-not-replace-the-original-task"),
            None,
            Some("/must/not/replace/the/original/location".into()),
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
            Some(vec!["must-not-replace-original-skills".into()]),
            Some("scout"),
            DispatchContextComposition {
                elements: Some(vec!["must-not-replace-original-elements".into()]),
                variables: None,
                assembly: Some("must-not-replace-original-assembly".into()),
                skills: Some(vec!["must-not-replace-original-composition-skills".into()]),
            },
            "delegate-second",
            None,
            "agent-a",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("second delegation completes");

    let attributed = storage
        .list_audit_events_by_session(child_session_id)
        .await
        .unwrap();
    let continued_draws = attributed
        .iter()
        .filter(|event| event.entity_id == crate::experimentation::LOCATION_TASK_PROMPT)
        .collect::<Vec<_>>();
    assert_eq!(
        continued_draws.len(),
        1,
        "continuation does not redraw the task prompt"
    );
    assert_eq!(
        continued_draws[0].id, creation_draws[0].id,
        "continuation reuses the creation decision instead of recording a parent turn as child activity"
    );
    let sessions_after_second = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list child sessions");
    assert_eq!(
        sessions_after_second.len(),
        1,
        "naming a child already delegated to continues it rather than opening a second"
    );
    assert_eq!(sessions_after_second[0].id, child_session_id);

    {
        let requests = captured_requests.lock().expect("captured requests");
        assert_eq!(requests.len(), 2, "two child turns ran");
        let second = requests[1]
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            second.contains("scout the eastern approach")
                && second.contains("the eastern approach is clear")
                && second.contains("the bridge is unsafe after dusk"),
            "the returned-to child still sees what it was told and what it answered: {second}"
        );
        // The child's first turn is sent again as it was first sent, its
        // time on the same message, so a cached prefix still matches.
        let conversation = |request: &swage_core::CompletionRequest| {
            request
                .messages
                .iter()
                .filter(|message| message.role() != Role::System)
                .map(|message| message.content().to_vec())
                .collect::<Vec<_>>()
        };
        let (first, second) = (conversation(&requests[0]), conversation(&requests[1]));
        assert_eq!(
            second[..first.len()],
            first[..],
            "the first turn is resent unchanged"
        );
        // The background handed down is delivered material on both turns,
        // so no cut keeps it in place of what the child was asked.
        let background_delivered = |request: &swage_core::CompletionRequest| {
            request
                .messages
                .iter()
                .find(|message| {
                    message
                        .text_content()
                        .contains("Inherited Background Context")
                })
                .is_some_and(ChatMessage::is_delivered)
        };
        assert!(
            background_delivered(&requests[0]) && background_delivered(&requests[1]),
            "the inherited background is delivered material on each turn"
        );
        let stamped = |message: &[swage_core::ContentPart]| {
            message
                .iter()
                .any(|part| swage_context::turn_time::turn_time_in(part).is_some())
        };
        assert_eq!(
            first
                .iter()
                .map(|message| stamped(message))
                .collect::<Vec<_>>(),
            [true, true],
            "each message the turn stored carries its time"
        );
    }

    handler
        .handle_delegation(
            "agent-b",
            "give me the final summary",
            None,
            None,
            None,
            None,
            None,
            Some("scout"),
            DispatchContextComposition::default(),
            "delegate-third",
            None,
            "agent-a",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("third delegation completes");
    {
        let requests = captured_requests.lock().expect("captured requests");
        assert_eq!(requests.len(), 3, "three child turns ran");
        let third = requests[2]
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        for retained in [
            "scout the eastern approach",
            "the eastern approach is clear",
            "now report what you found",
            "as I said, the eastern approach",
        ] {
            assert!(
                third.contains(retained),
                "the third turn must retain every earlier task and response ({retained:?}): {third}"
            );
        }
    }

    let parent = storage
        .get_session(session.id)
        .await
        .expect("session query")
        .expect("parent session");
    let rows =
        swage_storage::MessageStore::list_messages_by_thread(storage.as_ref(), child_thread.id)
            .await
            .unwrap();
    let mut inputs = 0;
    for row in rows.into_iter().filter(|row| row.role == Role::User) {
        let view = crate::service::recorded_message_view(storage.as_ref(), row)
            .await
            .unwrap();
        assert_eq!(view.helper_result, None, "the child received instructions");
        inputs += 1;
    }
    assert_eq!(inputs, 4, "three assignments and the inherited background");

    let registered = parent
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(DELEGATED_CHILDREN_METADATA_KEY))
        .and_then(|children| children["scout"].get(0))
        .expect("the parent records the child it named");
    assert_eq!(registered["agent_id"], "agent-b");
    assert_eq!(registered["session_id"], child_session_id.to_string());
    let child_metadata = sessions_after_second[0]
        .metadata
        .as_ref()
        .expect("named child keeps creation metadata");
    assert_eq!(
        child_metadata[DELEGATED_CHILD_REQUESTED_CWD_METADATA_KEY],
        serde_json::Value::Null
    );
    assert_eq!(
        child_metadata[DELEGATED_CHILD_SKILLS_METADATA_KEY],
        serde_json::Value::Null
    );
    assert_eq!(
        child_metadata[DELEGATED_CHILD_COMPOSITION_METADATA_KEY],
        serde_json::json!({})
    );

    let mismatch = handler
        .handle_delegation(
            "agent-c",
            "take over the scouting",
            None,
            None,
            None,
            None,
            None,
            Some("scout"),
            DispatchContextComposition::default(),
            "delegate-mismatch",
            None,
            "agent-a",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await;
    let mismatch = match mismatch {
        Err(error) => error,
        Ok(_) => panic!("a name already used for another agent must be refused"),
    };
    assert!(
        mismatch.to_string().contains("scout"),
        "the refusal names the child: {mismatch}"
    );
    assert_eq!(
        storage
            .list_sessions_by_agent_id("agent-c")
            .await
            .expect("list agent-c sessions")
            .len(),
        0,
        "a name collision must be refused before creating the replacement child"
    );
    assert_eq!(
        captured_requests.lock().expect("captured requests").len(),
        3,
        "a name collision must be refused before provider dispatch"
    );
}

#[tokio::test]
async fn named_child_placement_rederives_revoked_write_access() {
    let placement = tempfile::tempdir().expect("placement");
    let (state, session_id) = make_state_with_session(vec![]).await;
    let session = state
        .storage
        .get_session(session_id)
        .await
        .expect("session query")
        .expect("session");
    remember_for_test(
        &state,
        location_question(placement.path(), LocationAccess::Read),
        RememberedFor::Session { session_id },
    )
    .await;
    let authority_context_id = Uuid::new_v4();
    let metadata = serde_json::json!({
        WORKER_PLACEMENT_CWD_METADATA_KEY: placement.path(),
        WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
        WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: placement.path(),
        WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: authority_context_id,
    });

    let current = reauthorise_named_child_placement(
        &state,
        session.topic_id,
        Uuid::new_v4(),
        session_id,
        None,
        None,
        &metadata,
    )
    .await
    .expect("read authority remains valid")
    .expect("named child placement");

    assert!(!current.can_write, "the creation-time write bit is revoked");
    assert_eq!(current.authority_context_id, authority_context_id);
}

async fn continue_child_after_selection_change(invalid_pin: bool, registered: Option<&str>) {
    let _home = SwageHomeGuard::isolate();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.models.default = "original-route".into();
    config.providers.entries.insert(
        "test".into(),
        swage_config::ProviderEndpointConfig::default(),
    );
    config.providers.entries.insert(
        "second".into(),
        swage_config::ProviderEndpointConfig::default(),
    );
    for id in ["original", "changed"] {
        config.models.entries.insert(
            format!("{id}-route"),
            swage_config::ModelEndpointConfig {
                provider_id: if id == "original" { "test" } else { "second" }.into(),
                model_id: id.into(),
                default_effort: Some(swage_core::Effort::Low),
                capabilities: swage_config::ModelCapabilitiesConfig {
                    effort: Some(swage_core::EffortCapability::Levels {
                        levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                        can_disable: false,
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    let DelegationBoundsFixture {
        state,
        storage,
        topic,
        parent_turn,
        captured,
    } = delegation_bounds_state(
        vec![
            delegation_answer(),
            delegation_answer(),
            delegation_answer(),
        ],
        config,
    )
    .await;
    if let Some(value) = registered {
        let path = state.config_root.join("fixture-credential");
        std::fs::write(&path, value).unwrap();
        let request = serde_json::from_value(serde_json::json!({
            "name": "Fixture provider credential",
            "material_kind": "provider_key",
            "owner_kind": "service",
            "backend_kind": "file",
            "scope_kind": "gateway",
            "external_reference": path,
        }))
        .unwrap();
        crate::handlers::secrets::create_secret(
            axum::extract::State(state.clone()),
            crate::config_change::RouteCaller::default(),
            axum::http::HeaderMap::new(),
            crate::error::Json(request),
        )
        .await
        .unwrap();
    }
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "retained".into(),
            instructions: "Report the findings.".into(),
            model_id: Some("original-route".into()),
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());
    handler
        .handle_delegation(
            "a",
            "first",
            Some("retained"),
            None,
            None,
            None,
            None,
            Some("held"),
            DispatchContextComposition::default(),
            "first",
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .unwrap();
    {
        let mut changed = state.runtime_config.write().unwrap();
        changed.models.default = "changed-route".into();
        changed
            .models
            .entries
            .get_mut("original-route")
            .unwrap()
            .default_effort = Some(swage_core::Effort::High);
        if invalid_pin {
            changed.experimentation.enabled = true;
            changed.experimentation.locations.insert(
                crate::experimentation::LOCATION_TASK_PROMPT.into(),
                swage_config::model::ExperimentLocationConfig {
                    enabled: true,
                    forced_variant: Some("unregistered".into()),
                },
            );
        }
    }
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "retained".into(),
            instructions: "Report the findings.".into(),
            model_id: Some("changed-route".into()),
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let result = handler
        .handle_delegation(
            "a",
            "continue",
            Some("retained"),
            None,
            None,
            None,
            None,
            Some("held"),
            DispatchContextComposition::default(),
            "second",
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await;
    assert!(
        result.is_ok(),
        "an existing child ignores new forced pins: {:?}",
        result.err()
    );
    {
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2, "both child turns reached the provider");
        assert_eq!(
            requests[1].model, requests[0].model,
            "continuation retains its creation model"
        );
        assert_eq!(
            requests[0].effort.as_ref().map(|effort| effort.requested),
            Some(swage_core::Effort::Low),
            "creation applies the configured effort"
        );
        assert_eq!(
            requests[1].effort, requests[0].effort,
            "continuation retains its creation effort"
        );
    }
    if !invalid_pin {
        handler
            .handle_delegation(
                "a",
                "fresh",
                Some("retained"),
                None,
                None,
                None,
                None,
                Some("fresh"),
                DispatchContextComposition::default(),
                "fresh",
                None,
                "root",
                parent_turn,
                topic,
                CancellationToken::new(),
                DelegateCompletionMode::Wait,
                false,
            )
            .await
            .unwrap();
        {
            let requests = captured.lock().unwrap();
            assert_eq!(
                requests[2].model.as_deref(),
                Some("changed"),
                "fresh child uses the changed task model pin"
            );
        }
        let children = storage.list_sessions_by_agent_id("a").await.unwrap();
        assert!(
            children
                .iter()
                .filter_map(|child| child.delegated_selection.as_ref())
                .filter_map(|selection| selection.model.as_ref())
                .any(|model| model.provider_id == "second")
        );
    }
    let before_withdrawal = captured.lock().unwrap().len();
    state
        .runtime_config
        .write()
        .unwrap()
        .models
        .entries
        .remove("original-route");
    let error = handler
        .handle_delegation(
            "a",
            "continue after withdrawal",
            Some("retained"),
            None,
            None,
            None,
            None,
            Some("held"),
            DispatchContextComposition::default(),
            "withdrawn",
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .err()
        .expect("withdrawn child model must fail before dispatch");
    assert!(
        error
            .to_string()
            .contains("The named child's model 'original-route' is no longer offered"),
        "{error}"
    );
    assert_eq!(captured.lock().unwrap().len(), before_withdrawal);

    let child = storage
        .list_sessions_by_agent_id("a")
        .await
        .unwrap()
        .into_iter()
        .find(|child| {
            child
                .delegated_selection
                .as_ref()
                .is_some_and(|selection| selection.model_id == "original")
        })
        .unwrap();
    let selection = child.delegated_selection.as_ref().unwrap();
    let model = selection.model.as_ref().unwrap();
    assert_eq!(model.provider_id, "test");
    assert_eq!(model.default_effort, Some(swage_core::Effort::Low));
    let turns = storage.list_by_session(child.id).await.unwrap();
    let turns = storage.list_turns_by_thread(turns[0].id).await.unwrap();
    assert_eq!(turns.len(), 2);
    for turn in turns {
        assert_eq!(turn.state, TurnState::Completed);
        let snapshot: serde_json::Value =
            serde_json::from_str(&storage.get_snapshot(turn.id).await.unwrap().unwrap()).unwrap();
        assert_eq!(
            snapshot["selection"]["model_id"], "original",
            "the actual child snapshot carries its fixed selection"
        );
        assert_eq!(snapshot["selection"]["model"]["default_effort"], "low");
        assert_eq!(snapshot["selection"]["effort"]["requested"], "low");
    }
}

/// A named child continued after its session was switched runs under the
/// preset it was switched to: switched to asking before changes, its next
/// acting call waits for the person, and does not run under the
/// configuration's default.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_continued_named_child_runs_under_its_own_sessions_preset() {
    let _home = SwageHomeGuard::isolate();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.permission_preset = swage_protocol::client::permission::PermissionPreset::Unrestricted;
    let DelegationBoundsFixture {
        state,
        storage,
        topic,
        parent_turn,
        ..
    } = delegation_bounds_state(
        vec![
            delegation_answer(),
            vec![
                StreamChunk::ToolUse {
                    call_id: "acting".into(),
                    name: "delegate".into(),
                    arguments: serde_json::json!({"agent_id": "b", "message": "go"}),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            delegation_answer(),
        ],
        config,
    )
    .await;
    let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());
    let delegate = |message: &'static str| {
        handler.handle_delegation(
            "a",
            message,
            None,
            None,
            None,
            None,
            None,
            Some("held"),
            DispatchContextComposition::default(),
            message,
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
    };
    delegate("first").await.unwrap();
    let child = storage
        .list_sessions_by_agent_id("a")
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("the named child's session");
    assert_eq!(
        child.permission_preset,
        Some(swage_protocol::client::permission::PermissionPreset::Unrestricted),
        "the child stores the preset used by its first turn"
    );
    storage
        .set_session_permission_preset(child.id, crate::test_support::ASKS_BEFORE_CHANGES)
        .await
        .unwrap();
    delegate("second").await.unwrap();

    let thread = storage.list_by_session(child.id).await.unwrap()[0].id;
    let turns = storage.list_turns_by_thread(thread).await.unwrap();
    assert_eq!(turns.len(), 2);
    let calls = storage.list_tool_calls_by_turn(turns[1].id).await.unwrap();
    let acting = calls
        .iter()
        .find(|call| call.call_id == "acting")
        .expect("the continued child's acting call is recorded");
    assert_eq!(acting.status.as_deref(), Some("waiting"), "{acting:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_child_retains_model_and_effort_after_configuration_changes() {
    continue_child_after_selection_change(false, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_child_continues_under_an_invalid_new_prompt_pin() {
    continue_child_after_selection_change(true, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credential_matching_child_effort_preserves_creation_and_continuation() {
    continue_child_after_selection_change(false, Some("low")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegated_turn_uses_its_own_catalogue_key_for_plugin_settings() {
    use serde_json::json;
    use swage_protocol::client::plugin::SavePluginSettingsSection;

    let _home = SwageHomeGuard::isolate();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config
        .providers
        .entries
        .insert("local".into(), Default::default());
    config.models.default = "parent-route".into();
    // The plugin's tool shares its name with a bundle that holds another, and
    // is a variant, which is chosen only once the child's session exists.
    config.runtime.tools.permissions.allow = vec!["read_prefs".into()];
    config.runtime.tools.permissions.bundles =
        [("read_prefs".into(), vec!["file_read".into()])].into();
    for key in ["parent-route", "child-route"] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "same-upstream-model".into(),
                capabilities: swage_config::ModelCapabilitiesConfig {
                    accepts_supplied_reasoning: Some(true),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    let DelegationBoundsFixture {
        state,
        storage,
        topic,
        parent_turn,
        captured,
    } = delegation_bounds_state(
        vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "read-prefs".into(),
                    name: "read_prefs".into(),
                    arguments: json!({}),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            delegation_answer(),
        ],
        config,
    )
    .await;
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "a".into(),
            topic_id: Some(topic),
            display_name: "Worker".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: Some("child-route".into()),
            tool_permissions: Some(json!({
                "allow": ["read_prefs"], "deny": [], "bundles": {}, "require_approval": []
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let source = _home.path().join("prefs-source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("plugin.toml"),
        r#"
        name = "prefs"
        version = "1"
        description = "Editing preferences."
        script = "plugin.js"
        variant_of = ["tools.read_prefs"]
        [[provides.tools]]
        name = "read_prefs"
        description = "Read preferences."
        parameters = { type = "object" }
        [[provides.settings_sections]]
        name = "editing"
        label = "Editing"
        varies_by = "model"
        [provides.settings_sections.fields.mode]
        label = "Mode"
        default = "manifest-default"
    "#,
    )
    .unwrap();
    std::fs::write(
        source.join("plugin.js"),
        r#"
        swage.provide.tool("read_prefs", async (_, { settings }) => {
            const { model } = await swage.model();
            return model + ":" + settings.editing.mode;
        });
    "#,
    )
    .unwrap();
    state.plugins.install(&source, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("prefs", None, true, None)
        .await
        .unwrap();
    for (key, mode) in [
        (None, "saved-default"),
        (Some("parent-route"), "parent"),
        (Some("child-route"), "child"),
    ] {
        let request: SavePluginSettingsSection = serde_json::from_value(json!({
            "revision": 1, "values": { "mode": mode }
        }))
        .unwrap();
        crate::plugin::settings::save(
            &state,
            "prefs",
            "editing",
            key,
            request,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();
    }
    let outcome = GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "a",
            "Read my preferences",
            None,
            None,
            None,
            None,
            None,
            Some("prefs"),
            DispatchContextComposition::default(),
            "delegate-prefs",
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, DelegationOutcome::Completed(_)));
    let requests = std::mem::take(&mut *captured.lock().unwrap());
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .messages
            .iter()
            .filter_map(ChatMessage::tool_replay)
            .flatten()
            .any(|part| matches!(
                part, swage_core::ToolReplayPart::ToolResult { content, is_error: false, .. }
                    if content.contains("child-route:child")
            )),
        "{:?}",
        requests[1].messages
    );
    let child = storage
        .list_sessions_by_agent_id("a")
        .await
        .unwrap()
        .remove(0);
    let thread = storage.list_by_session(child.id).await.unwrap().remove(0);
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    let snapshot: serde_json::Value =
        serde_json::from_str(&storage.get_snapshot(turn.id).await.unwrap().unwrap()).unwrap();
    assert_eq!(
        snapshot["effective_tool_permissions"],
        json!({
            "sent": ["read_prefs"], "allow": ["read_prefs"], "deny": [], "require_approval": []
        }),
        "the record names the tool the plugin gave the child"
    );
}

/// A delegation in a scope that switches off every model it had is refused,
/// not sent to the installation's provider in their place.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegation_in_a_scope_with_every_model_switched_off_reaches_no_provider() {
    let _swage_home = SwageHomeGuard::isolate();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("delegate".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![vec![StreamChunk::Done {
        finish_reason: None,
    }]]);
    let mut config = swage_config::ResolvedConfig::default();
    config.models.withheld.insert(
        "switched-off".into(),
        swage_config::ModelEndpointConfig {
            model_id: "switched-off-wire".into(),
            offered: false,
            ..Default::default()
        },
    );
    let state = AppState::for_test(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let error = GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "gateway",
            "answer",
            None,
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "call",
            None,
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .err()
        .expect("the delegation is refused");
    assert!(error.to_string().contains("No model is offered"), "{error}");
    assert!(captured.lock().unwrap().is_empty());
}

/// A named child set going again with `detach` outlives the turn that did
/// it, and what it does is still that turn's work: here, that of an agent
/// whose message started the turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_detached_continuation_keeps_whose_message_set_it_going() {
    let _swage_home = SwageHomeGuard::isolate();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let sender = storage.create_session(new_session(topic.id)).await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    crate::test_support::register_test_agent(storage.as_ref(), "reader").await;
    let answer = || {
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]
    };
    let (provider, _captured) = CapturingMultiRoundProvider::new(vec![answer(), answer()]);
    let state = AppState::for_test(
        storage.clone() as Arc<dyn swage_storage::store::Storage>,
        storage.clone() as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());
    let mut continued = None;
    for (sent, mode) in [
        (false, DelegateCompletionMode::Wait),
        (true, DelegateCompletionMode::Detach),
    ] {
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        if sent {
            let work = crate::work_behind::of_session(&state, sender.id)
                .await
                .unwrap();
            crate::work_behind::keep(
                &state,
                Some(session.id),
                crate::work_behind::TURN,
                turn.id,
                &work,
            )
            .await
            .unwrap();
        }
        let outcome = handler
            .handle_delegation(
                "reader",
                "carry on",
                None,
                None,
                None,
                None,
                None,
                Some("reader"),
                DispatchContextComposition::default(),
                if sent { "again" } else { "first" },
                None,
                "gateway",
                turn.id,
                topic.id,
                CancellationToken::new(),
                mode,
                false,
            )
            .await
            .expect("the child is set going");
        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();
        if let DelegationOutcome::Detached(detached) = outcome {
            continued = Some(detached);
        }
    }
    let continued = continued.expect("the second is detached");

    let kept = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(kept) =
                crate::work_behind::kept(&state, crate::work_behind::TURN, continued.child_turn_id)
                    .await
                    .unwrap()
            {
                return kept;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the child's turn keeps whose work it is");
    assert!(kept.sessions.contains(&sender.id), "{kept:?}");
    let opened = storage
        .get_session(continued.child_session_id)
        .await
        .unwrap()
        .unwrap();
    let opened = crate::work_behind::opened_in(&opened).expect("the child keeps what opened it");
    assert_eq!(opened.sessions, vec![session.id]);
}

/// A continued child opens afresh, as any conversation does, where a folder
/// it was sent guidance from is no longer trusted or what it was sent holds
/// a value stored as a secret since.
#[tokio::test(flavor = "multi_thread")]
async fn a_continued_child_is_not_sent_again_what_was_taken_away() {
    const TOKEN: &str = "tok-5f1e0c9a77";
    let _swage_home = SwageHomeGuard::isolate();
    let _key = crate::secret::tests::with_secret_env().await;
    let fixture = delegation_bounds_state(
        (0..5).map(|_| delegation_answer()).collect(),
        swage_config::ResolvedConfig::default(),
    )
    .await;
    let folder = tempfile::tempdir().unwrap();
    let guidance = folder.path().join("AGENTS.md");
    std::fs::write(&guidance, format!("Release with {TOKEN}.")).unwrap();
    let attachment = swage_storage::store::WorkspaceAttachmentStore::create_workspace_attachment(
        &*fixture.storage,
        swage_storage::NewWorkspaceAttachment {
            topic_id: fixture.topic,
            label: "Project".into(),
            path: folder
                .path()
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        },
    )
    .await
    .unwrap();
    let handler = GatewayDelegationHandler::unlimited_for_tests(fixture.state.clone());
    let delegate = async |call_id: &str| {
        let outcome = handler
            .handle_delegation(
                "a",
                "Report the findings.",
                None,
                None,
                None,
                None,
                None,
                Some("reader"),
                DispatchContextComposition::default(),
                call_id,
                None,
                "root",
                fixture.parent_turn,
                fixture.topic,
                CancellationToken::new(),
                DelegateCompletionMode::Wait,
                false,
            )
            .await
            .expect("the child completes");
        assert!(matches!(outcome, DelegationOutcome::Completed(_)));
    };
    delegate("first").await;
    delegate("unchanged").await;
    fixture
        .state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Release token".into(),
            material_kind: "plugin_secret".into(),
            owner_kind: "service".into(),
            backend_kind: "managed".into(),
            scope_kind: "plugin".into(),
            scope_id: Some("release".into()),
            metadata: None,
            value: Some(TOKEN.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    std::fs::write(&guidance, "Release with the stored token.").unwrap();
    delegate("stored").await;
    delegate("goes on").await;
    swage_storage::store::WorkspaceAttachmentStore::set_workspace_trust(
        &*fixture.storage,
        attachment.id,
        false,
    )
    .await
    .unwrap();
    delegate("distrusted").await;

    let requests: Vec<String> = fixture
        .captured
        .lock()
        .unwrap()
        .iter()
        .map(|request| serde_json::to_string(&request.messages).unwrap())
        .collect();
    assert_eq!(requests.len(), 5);
    let holds = |text: &str| -> Vec<bool> {
        requests
            .iter()
            .map(|request| request.contains(text))
            .collect()
    };
    assert_eq!(holds(TOKEN), [true, true, false, false, false]);
    assert_eq!(
        holds("Release with the stored token."),
        [false, false, true, true, false]
    );
}
