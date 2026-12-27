use uuid::Uuid;

use swage_core::{GatewayError, StorageError};
use swage_storage::NewTurn;

use crate::state::AppState;
use crate::thread_selection::resolve_thread_for_session;
use crate::turn::Limits;
use crate::turn::ownership::OwnedTurn;
use crate::turn::{TurnAuthority, TurnInput};

/// Map a placeholder-turn insertion failure to a gateway error.
///
/// The store registers a live turn only where its session is free: no turn
/// live on any of its threads and no message waiting in its queue. The
/// in-memory pre-check below catches the common case, but two automated runs
/// racing on a shared continuation session can both pass it, and a message
/// can be queued in between. The store's refusal is that overlap, not an
/// internal fault, so it becomes `TurnInProgress` and the caller queues
/// behind. This mirrors the interactive turn path's
/// `map_turn_creation_error`.
fn map_placeholder_turn_creation_error(error: StorageError, session_id: Uuid) -> GatewayError {
    match error {
        StorageError::ConstraintViolation(_) => GatewayError::TurnInProgress { session_id },
        other => GatewayError::Storage(other),
    }
}

pub async fn create_placeholder_turn(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    message: &str,
) -> Result<Uuid, GatewayError> {
    create_placeholder_turn_within(state, session_id, agent_id, message, &Limits::NONE).await
}

/// A placeholder turn for work that came with `limits`.
pub(crate) async fn create_placeholder_turn_within(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    message: &str,
    limits: &Limits,
) -> Result<Uuid, GatewayError> {
    if state.turn_ownership.session(session_id).is_held().await {
        return Err(GatewayError::TurnInProgress { session_id });
    }
    record_placeholder(state, session_id, agent_id, message, limits).await
}

/// Hold the session from the moment the placeholder is recorded so Stop
/// reaches work done before the turn enters the coordinator.
pub(crate) async fn claim_placeholder_turn(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    message: &str,
) -> Result<OwnedTurn, GatewayError> {
    let claim = state
        .turn_ownership
        .session(session_id)
        .claim()
        .await
        .ok_or(GatewayError::TurnInProgress { session_id })?;
    let turn_id = record_placeholder(state, session_id, agent_id, message, &Limits::NONE).await?;
    Ok(claim.start(turn_id, tokio_util::sync::CancellationToken::new()))
}

async fn record_placeholder(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    message: &str,
    limits: &Limits,
) -> Result<Uuid, GatewayError> {
    let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None).await?;
    let existing_turns = state.storage.list_turns_by_thread(thread.id).await?;
    if existing_turns.iter().any(|turn| !turn.state.is_terminal()) {
        return Err(GatewayError::TurnInProgress { session_id });
    }

    let turn = state
        .storage
        .create_attributed_turn(
            NewTurn {
                thread_id: thread.id,
                agent_id: agent_id.to_string(),
                state: swage_storage::TurnState::Pending,
                user_input: Some(message.to_string()),
                parent_turn_id: None,
            },
            swage_storage::model::TurnAttribution {
                automation_owned: true,
                limits_handed_on: limits.stored(),
                ..Default::default()
            },
        )
        .await
        .map_err(|error| map_placeholder_turn_creation_error(error, session_id))?;
    Ok(turn.id)
}

pub async fn run_placeholder_turn(
    state: &AppState,
    session_id: Uuid,
    input: impl Into<crate::turn::TurnInput>,
    turn_id: Uuid,
) -> Result<String, GatewayError> {
    let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None).await?;
    execute_placeholder(
        state,
        session_id,
        Some(thread.id),
        input.into(),
        turn_id,
        TurnAuthority::Recorded(turn_id),
    )
    .await
}

pub(crate) async fn run_claimed_turn(
    state: &AppState,
    owner: OwnedTurn,
    input: TurnInput,
) -> Result<String, GatewayError> {
    execute_placeholder(
        state,
        owner.session_id(),
        None,
        input,
        owner.id(),
        TurnAuthority::Owned(owner),
    )
    .await
}

async fn execute_placeholder(
    state: &AppState,
    session_id: Uuid,
    thread_id: Option<Uuid>,
    input: TurnInput,
    turn_id: Uuid,
    authority: TurnAuthority,
) -> Result<String, GatewayError> {
    let has_step_dependencies = input.step_failure_plan.is_some();
    Box::pin(crate::turn::process_turn_with_existing_turn(
        state,
        session_id,
        thread_id,
        input,
        None,
        None,
        None,
        None,
        authority,
        crate::turn::TurnAttendance::Unattended,
    ))
    .await?;

    let turn = state.storage.get_turn(turn_id).await?.ok_or_else(|| {
        GatewayError::RuntimeError(format!(
            "turn {turn_id} not found after automated execution"
        ))
    })?;
    // Ordinary callers keep the no-response error when there is no reply.
    // A partial reply from a failed turn cannot count as a successful output.
    if (has_step_dependencies || turn.assistant_response.is_some())
        && !matches!(
            turn.state,
            swage_storage::TurnState::Completed | swage_storage::TurnState::Incomplete
        )
    {
        return Err(GatewayError::RuntimeError(
            turn.failure_message
                .unwrap_or_else(|| format!("The turn ended as {}.", turn.state)),
        ));
    }
    turn.assistant_response.ok_or_else(|| {
        GatewayError::RuntimeError("automated turn completed without assistant response".into())
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::Value;

    use swage_core::{FinishReason, StreamChunk};

    use super::*;
    use crate::test_support::{
        make_state_with_approval_gated_echo, make_state_with_config, make_state_with_session,
        sandboxed_turn_config,
    };

    #[tokio::test]
    async fn automated_turn_without_a_response_reports_a_runtime_failure() {
        use crate::test_support::{
            EmptyPendingProvider, MockStorage, make_state_with_provider_and_root,
        };
        let polled = Arc::new(tokio::sync::Notify::new());
        let (state, session_id) = make_state_with_provider_and_root(
            Arc::new(EmptyPendingProvider {
                stream_polled: polled.clone(),
            }),
            Arc::new(MockStorage::new()),
            None,
        )
        .await;
        let state = Arc::new(state);
        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Work")
            .await
            .unwrap();
        let execution = tokio::spawn({
            let state = state.clone();
            async move { run_placeholder_turn(&state, session_id, "Work", turn_id).await }
        });
        tokio::time::timeout(crate::test_support::HANG_BOUND, polled.notified())
            .await
            .expect("automated turn reaches its provider");
        crate::turn::cancel_turn(&state, session_id).await.unwrap();
        let error = execution.await.unwrap().expect_err("no assistant response");
        let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, swage_storage::TurnState::Cancelled);
        assert!(turn.assistant_response.is_none());
        assert_eq!(
            serde_json::to_value(crate::error::error_code(&error)).unwrap(),
            "runtime_error"
        );
        assert!(
            error
                .to_string()
                .contains("automated turn completed without assistant response")
        );
        assert!(!error.to_string().contains("validation error"));
        assert!(!error.is_retriable());
        let api_error = crate::error::ApiError::from(error);
        assert_eq!(
            api_error.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn automated_turn_with_a_missing_record_reports_a_runtime_failure() {
        use crate::test_support::{MockStorage, make_state_with_storage};
        let storage = Arc::new(MockStorage::new());
        storage.remove_completed_turn_on_read();
        let (state, session_id) = make_state_with_storage(
            vec![
                StreamChunk::Delta {
                    content: "Completed before record loss".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
            storage.clone(),
        )
        .await;
        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Work")
            .await
            .unwrap();
        assert!(storage.db.lock().await.turns.contains_key(&turn_id));
        let error = run_placeholder_turn(&state, session_id, "Work", turn_id)
            .await
            .expect_err("the completed turn record was lost");
        assert!(!storage.db.lock().await.turns.contains_key(&turn_id));
        assert!(state.storage.get_snapshot(turn_id).await.unwrap().is_some());
        assert!(
            error
                .to_string()
                .contains(&format!("turn {turn_id} has no record at its ending")),
            "{error}"
        );
        assert_eq!(
            serde_json::to_value(crate::error::error_code(&error)).unwrap(),
            "runtime_error"
        );
        assert!(!error.to_string().contains("validation error"));
        assert!(!error.is_retriable());
    }

    #[test]
    fn placeholder_turn_constraint_maps_to_turn_in_progress() {
        // A raw turns-table uniqueness violation must never surface as such —
        // it is the atomic overlap guard firing, so it reads as an in-flight
        // turn, not an internal storage fault.
        let session_id = Uuid::new_v4();
        let mapped = map_placeholder_turn_creation_error(
            StorageError::ConstraintViolation("UNIQUE constraint failed: turns.thread_id".into()),
            session_id,
        );
        assert!(matches!(
            mapped,
            GatewayError::TurnInProgress { session_id: id } if id == session_id
        ));

        // Other storage errors pass through untouched.
        let mapped = map_placeholder_turn_creation_error(
            StorageError::QueryFailed("disk gone".into()),
            session_id,
        );
        assert!(matches!(mapped, GatewayError::Storage(_)));
    }

    /// What a schedule and a memory pass run.
    #[tokio::test]
    async fn a_view_opened_on_an_automated_turn_is_given_the_turn_so_far() {
        let (state, session_id) = crate::test_support::make_state_with_tool_provider(
            crate::test_support::half_written_turn("echo"),
        )
        .await;
        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Sort the entries")
            .await
            .unwrap();
        let running = tokio::spawn({
            let state = state.clone();
            async move { run_placeholder_turn(&state, session_id, "Sort the entries", turn_id).await }
        });

        let (opened, mut events) =
            crate::test_support::open_half_written_turn(&state, session_id).await;
        assert_eq!(opened, turn_id);
        crate::turn::cancel_turn(&state, session_id).await.unwrap();
        let _ = running.await.unwrap();
        let ended = std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, crate::websocket::ServerEvent::Cancelled { turn_id } if turn_id == opened));
        assert!(ended, "the view hears the turn end");
    }

    #[tokio::test]
    async fn automated_placeholder_turn_receives_provider_visible_snapshot() {
        let (state, session_id) = make_state_with_session(vec![
            StreamChunk::Delta {
                content: "Automated answer".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ])
        .await;

        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Automated hello")
            .await
            .expect("create automated placeholder");
        let response = run_placeholder_turn(&state, session_id, "Automated hello", turn_id)
            .await
            .expect("automated turn should complete");

        assert_eq!(response, "Automated answer");
        let snapshot = state
            .storage
            .get_snapshot(turn_id)
            .await
            .expect("get snapshot")
            .expect("automated placeholder should receive context snapshot");
        let parsed: Value = serde_json::from_str(&snapshot).expect("snapshot should be JSON");
        let provider_request = &parsed["provider_visible"]["requests"][0];
        assert_eq!(provider_request["round"], serde_json::json!(1));
        assert!(
            provider_request["request"]["body"]["messages"].is_array(),
            "automated turn snapshot should include provider-visible messages"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_records_the_boundary_its_dispatcher_settled_at() {
        let reply = || {
            vec![
                StreamChunk::Delta {
                    content: "Done.".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ]
        };

        // On a host: the test harness stands in for the sandbox.
        let (state, session_id) = make_state_with_config(reply(), sandboxed_turn_config()).await;
        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Hello")
            .await
            .unwrap();
        run_placeholder_turn(&state, session_id, "Hello", turn_id)
            .await
            .unwrap();
        let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(
            turn.execution_isolation,
            Some(swage_storage::TurnIsolation::Isolated),
            "every settled turn carries where it ran"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scheduled_brief_is_recorded_by_its_origin_and_announced_to_open_views() {
        // The brief rides the user role to the model, so the record must say
        // a person did not type it — and an open view of the continued
        // conversation learns of it live, never only on reload.
        let (state, session_id) = make_state_with_session(vec![
            StreamChunk::Delta {
                content: "Inbox summarised".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ])
        .await;
        let mut announcements = state.broadcast.subscribe();

        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Summarise the inbox")
            .await
            .expect("create scheduled placeholder");
        run_placeholder_turn(
            &state,
            session_id,
            crate::turn::TurnInput::text("Summarise the inbox")
                .with_origin(swage_storage::MessageOrigin::Schedule),
            turn_id,
        )
        .await
        .expect("scheduled turn should complete");

        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .expect("thread");
        let messages = state
            .storage
            .list_messages_by_thread(thread.id)
            .await
            .expect("messages");
        let origins: Vec<_> = messages
            .iter()
            .map(|message| (message.role, message.origin))
            .collect();
        assert_eq!(
            origins,
            vec![
                (
                    swage_core::Role::User,
                    swage_storage::MessageOrigin::Schedule
                ),
                (
                    swage_core::Role::Assistant,
                    swage_storage::MessageOrigin::Assistant
                ),
            ]
        );

        let announced = std::iter::from_fn(|| announcements.try_recv().ok())
            .find(|event| matches!(event, crate::websocket::ServerEvent::MessageAppended { .. }))
            .expect("the brief is announced on the broadcast");
        match announced {
            swage_protocol::client::websocket::ServerEvent::MessageAppended {
                session_id: announced_session,
                message,
            } => {
                assert_eq!(announced_session, session_id);
                assert_eq!(
                    message.id, messages[0].id,
                    "the announced view is the recorded row"
                );
                assert_eq!(message.origin, swage_storage::MessageOrigin::Schedule);
                assert_eq!(message.content, "Summarise the inbox");
            }
            other => panic!("expected the brief's announcement, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_typed_message_is_not_announced_to_its_own_author() {
        // The person's view already holds what they typed; announcing it
        // would show it twice. Only a row they did not write is announced.
        let (state, session_id) = make_state_with_session(vec![
            StreamChunk::Delta {
                content: "Hello back".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ])
        .await;
        let mut announcements = state.broadcast.subscribe();

        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Hello")
            .await
            .expect("create placeholder");
        run_placeholder_turn(&state, session_id, "Hello", turn_id)
            .await
            .expect("turn should complete");

        assert!(
            !std::iter::from_fn(|| announcements.try_recv().ok()).any(|event| matches!(
                event,
                crate::websocket::ServerEvent::MessageAppended { .. }
            )),
            "a person's own message is never announced back to them"
        );
    }

    /// Where the installation skips questions, `false` in the agent's own file
    /// has a file call outside its folder neither ask nor be refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn questions_the_installation_skips_stay_skipped_whatever_an_agents_file_says() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let note = outside.path().join("note.txt");
        std::fs::write(&note, "the note's own words").unwrap();
        let rounds = vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "outside".into(),
                    name: "file_read".into(),
                    arguments: serde_json::json!({ "path": note }),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Read it".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
        ];
        let (state, session_id) = crate::test_support::make_state_with_provider_and_root(
            Arc::new(crate::test_support::MultiRoundMockProvider::new(rounds)),
            Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_path_buf()),
        )
        .await;
        let mut installed = state.active_config();
        installed.dangerously_skip_permissions = true;
        state.replace_runtime(
            installed,
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
                crate::tool::file_read::FileReadTool {
                    max_output_bytes: 64 * 1024,
                },
            )
                as Arc<dyn crate::tool::Tool>]),
        );
        let agent = swage_core::ScopeLocation::General.agent_dir(root.path(), "gateway");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("config.toml"),
            "dangerously_skip_permissions = false\n",
        )
        .unwrap();

        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Read the note")
            .await
            .unwrap();
        run_placeholder_turn(&state, session_id, "Read the note", turn_id)
            .await
            .unwrap();

        assert!(state.storage.list_approvals().await.unwrap().is_empty());
        let calls = state
            .storage
            .list_tool_calls_by_turn(turn_id)
            .await
            .unwrap();
        assert_eq!(calls[0].status.as_deref(), Some("success"), "{calls:?}");
        assert!(
            calls[0]
                .result
                .as_deref()
                .is_some_and(|result| result.contains("the note's own words"))
        );
    }

    #[tokio::test]
    async fn a_scheduled_turn_leaves_the_question_for_a_gated_tool_and_goes_on() {
        let rounds = vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "scheduled-echo".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({ "text": "scheduled" }),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Scheduled tool completed".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
        ];
        let (state, session_id) = make_state_with_approval_gated_echo(rounds).await;
        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Use echo")
            .await
            .expect("create scheduled placeholder");

        let response = run_placeholder_turn(&state, session_id, "Use echo", turn_id)
            .await
            .expect("a scheduled turn waits for no answer");

        assert_eq!(response, "Scheduled tool completed");
        let asked = state.storage.list_all_pending().await.unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].tool_name.as_deref(), Some("echo"));
        let calls = state
            .storage
            .list_tool_calls_by_turn(turn_id)
            .await
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].status.as_deref(), Some("waiting"));
    }

    #[tokio::test]
    async fn unattended_turn_respects_explicit_sandbox_disablement_and_records_it_on_the_turn() {
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.enabled = false;
        let (state, session_id) = make_state_with_config(
            vec![
                StreamChunk::Delta {
                    content: "Explicitly unsandboxed".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(swage_core::FinishReason::Stop),
                },
            ],
            config,
        )
        .await;
        let turn_id = create_placeholder_turn(&state, session_id, "gateway", "Run unsandboxed")
            .await
            .expect("create automated placeholder");

        let response = run_placeholder_turn(&state, session_id, "Run unsandboxed", turn_id)
            .await
            .expect("explicit sandbox disablement should apply to unattended execution");
        assert_eq!(response, "Explicitly unsandboxed");

        let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, swage_storage::TurnState::Completed);
        assert_eq!(
            turn.execution_isolation,
            Some(swage_storage::TurnIsolation::SandboxDisabled)
        );
        // The relaxation was recorded where it was made; the turn adds no
        // audit event of its own for it.
        let events = state.storage.list_audit_events().await.unwrap();
        assert!(
            !events
                .iter()
                .any(|event| event.event_kind.starts_with("execution_")),
            "{events:?}"
        );
    }
}
