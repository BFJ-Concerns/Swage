//! Core agent struct and public API.
//!
//! The [`Agent`] is the central runtime component. It owns all dependencies,
//! manages sessions and threads, and processes messages through the LLM with
//! tool dispatch, hooks, leak detection, and context compaction.

use std::sync::Arc;

use uuid::Uuid;

use serde_json::Value;
use swage_core::{
    ChatMessage, CompletionRequest, ReasoningReplay, Role, StreamChunk, ToolCall, ToolResult,
    build_tool_round_messages_with_reasoning, compact_tool_result_for_model_with_reference,
    extract_tool_result_metadata, tool_result_reference,
};
use swage_hook::{HookEvent, HookOutcome, HookRegistry};
use swage_protocol::client::question::{AlsoOpens, QuestionOwner};
use swage_protocol::client::resource::{RefusedBecause, Resource, ResourceItem, Standing};
use swage_provider::LlmProvider;
use swage_safety::LeakDetector;
use swage_storage::{Decision, NewToolCall, NewTurn, Storage, ThreadState, TurnState};
use swage_tool::dispatch::ToolDispatcher;
use swage_tool::output::ToolOutput;

use crate::approval::{
    ApprovalChannelRegistrar, LocationAccess, PreToolUseOutcome, QuestionPlace, QuestionSubject,
    ToolDispatchResult,
};
use crate::config::AgentConfig;
use crate::context::{AgentToolContext, TurnExecutionContext};
use crate::error::AgentError;
use crate::event::{AgentEvent, ProviderRoundOutcome, SchemaValidationError};
use crate::extraction::{extract_json_values, mask_reply_secrets};
use crate::message::{OutboundMessage, TurnRequest};
use crate::model_call::{ModelReply, ReplyCalls};

pub(crate) mod hosted_turn;
mod round_calls;
mod tool_call;

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use swage_core::{PermissionDeniedReason, ToolError};

    use super::{compact_tool_error_detail, format_tool_error_for_model};

    #[test]
    fn format_tool_error_for_model_keeps_invalid_parameters_compact() {
        let error = ToolError::InvalidParameters {
            name: "file_edit".to_string(),
            message:
                "missing required field `edits`\n\nschema dump: {\"properties\":{\"edits\":[]}}"
                    .to_string(),
        };

        let formatted = format_tool_error_for_model(&error.execution_uncertain());

        assert_eq!(
            formatted,
            "Tool error: invalid parameters for `file_edit`: missing required field `edits`. Correct the arguments and retry."
        );
        assert!(!formatted.contains("schema dump"));
    }

    #[test]
    fn model_error_rendering_distinguishes_post_work_rejection_from_refusal() {
        let _root = tempfile::tempdir().unwrap();
        for (name, detail) in [
            (
                "url_fetch",
                "offset_bytes is only supported for text and JSON responses",
            ),
            (
                "file_read",
                "offset_bytes must be a valid UTF-8 byte boundary",
            ),
        ] {
            let refusal = ToolError::InvalidParameters {
                name: name.to_string(),
                message: detail.to_string(),
            };
            let before = format_tool_error_for_model(&refusal);
            assert_eq!(
                before,
                format!(
                    "Tool error: invalid parameters for `{name}`: {detail}. Correct the arguments and retry."
                )
            );
            let after =
                format_tool_error_for_model(&refusal.after_execution().execution_uncertain());
            assert!(
                after.contains("operation ran before its result was rejected"),
                "{name}: {after}"
            );
            assert!(
                after.contains(&before),
                "source detail and advice lost: {after}"
            );
        }
    }

    #[test]
    fn a_refusal_before_execution_reaches_the_model_and_the_record_as_not_run() {
        let source = ToolError::InvalidParameters {
            name: "tool_result_read".to_string(),
            message: "reference must be a compact tool-result reference".to_string(),
        };
        let detail = format_tool_error_for_model(&source);
        // The executor's own wrapping keeps the tool's declaration.
        let refused = source.before_execution().execution_uncertain();
        assert_eq!(format_tool_error_for_model(&refused), detail);
        assert_eq!(
            refused.execution(),
            swage_protocol::client::conversation::ToolExecution::refused()
        );
    }

    #[test]
    fn a_question_that_waits_reaches_the_model_whole_and_offers_no_retry() {
        use swage_protocol::client::resource::{
            LackedResource, RefusedBecause, ResourceRefusal, Standing,
        };
        use swage_tool::question::QuestionError;

        let waiting = QuestionError::Waiting.to_string();
        let site = swage_protocol::client::question::QuestionSubject::Site {
            host: "example.org".into(),
        };
        let error = || QuestionError::Waiting.into_tool_error("browser_navigate".into(), &site);
        let after_a_click = ToolError::ExecutionUncertain {
            source: Box::new(error()),
        };
        for error in [error().execution_uncertain(), after_a_click] {
            assert_eq!(format_tool_error_for_model(&error), format!("{waiting}."));
        }

        let lacking = |because| {
            let told = format_tool_error_for_model(&ToolError::ResourceRefused {
                name: "shell".into(),
                refusal: Box::new(ResourceRefusal {
                    lacks: vec![LackedResource {
                        name: "folder:/srv/notes".into(),
                        standing: Standing::MustAsk,
                        because: Some(because),
                    }],
                    ..ResourceRefusal::default()
                }),
            });
            serde_json::from_str::<serde_json::Value>(&told).unwrap()
        };
        let says_it_waits = |because| {
            let told = &lacking(because)[swage_tool::run_access::ABOUT_REFUSED];
            told.as_str().unwrap().contains(&waiting)
        };
        assert!(says_it_waits(RefusedBecause::Waiting));
        assert!(!says_it_waits(RefusedBecause::Declined));
    }

    /// The model never saw the question, so it is told what the no was to,
    /// whether the call can have done anything, and nothing of trying again.
    #[test]
    fn a_persons_no_reaches_the_model_whole_and_offers_no_retry() {
        use swage_protocol::client::question::{LocationAccess, QuestionSubject};
        use swage_tool::question::QuestionError;

        let folder = format!("/srv/{}", "notes/".repeat(80));
        for (subject, asked) in [
            (
                QuestionSubject::Location {
                    path: folder.clone(),
                    access: LocationAccess::Write,
                },
                folder.as_str(),
            ),
            (
                QuestionSubject::Site {
                    host: "example.org".into(),
                },
                "example.org",
            ),
        ] {
            let error = || QuestionError::Rejected.into_tool_error("a_tool".into(), &subject);
            let not_run = format_tool_error_for_model(&error().before_execution());
            let may_have_run = format_tool_error_for_model(&error());
            for told in [&not_run, &may_have_run] {
                assert!(told.contains(asked), "{told}");
                assert!(!told.contains("retry"), "{told}");
            }
            assert_ne!(not_run, may_have_run);
            for ran in [
                error().execution_uncertain(),
                error().after_execution(),
                error().before_execution().after_execution(),
            ] {
                assert_eq!(format_tool_error_for_model(&ran), may_have_run);
            }
        }
    }

    #[test]
    fn model_error_rendering_preserves_uncertain_execution() {
        let _root = tempfile::tempdir().unwrap();
        let source = ToolError::Timeout {
            name: "shell".to_string(),
            duration: Duration::from_secs(30),
        };
        let detail = format_tool_error_for_model(&source);
        let rendered = format_tool_error_for_model(&source.execution_uncertain());
        assert!(rendered.contains("operation may have run"), "{rendered}");
        assert!(
            rendered.contains(&detail),
            "source detail and advice lost: {rendered}"
        );
        assert!(!rendered.contains("operation ran before"), "{rendered}");
    }

    #[test]
    fn format_tool_error_for_model_labels_permission_denial() {
        let error = ToolError::PermissionDenied {
            name: "shell".to_string(),
            reason: PermissionDeniedReason::ExplicitlyDenied,
        };

        let formatted = format_tool_error_for_model(&error);

        assert_eq!(
            formatted,
            "Tool error: `shell` is not permitted for this turn (explicitly denied). Choose an allowed tool or ask for access."
        );
    }

    #[test]
    fn a_refused_call_reads_as_not_run_with_the_refuser_s_reason_whole() {
        let refused = |reason: Option<&str>| ToolError::Refused {
            name: "shell".to_string(),
            reason: reason.map(str::to_string),
        };

        let formatted = format_tool_error_for_model(&refused(Some(
            "Cannot proceed\n\nAccepted: commands under /srv/app\n",
        )));
        assert_eq!(
            formatted,
            "Tool error: `shell` did not run. A check configured on this installation refused the call before it started, so none of it took effect. The reason it gave:\nCannot proceed\n\nAccepted: commands under /srv/app"
        );
        // The executor's wrapping of whatever a dispatch returns changes
        // neither the wording nor the record.
        assert_eq!(
            format_tool_error_for_model(
                &refused(Some(
                    "Cannot proceed\n\nAccepted: commands under /srv/app\n"
                ))
                .execution_uncertain()
            ),
            formatted
        );
        assert!(!formatted.contains("may have run"), "{formatted}");

        for unexplained in [None, Some(" \n")] {
            assert_eq!(
                format_tool_error_for_model(&refused(unexplained)),
                "Tool error: `shell` did not run. A check configured on this installation refused the call before it started, so none of it took effect. It gave no reason."
            );
        }
    }

    #[test]
    fn format_tool_error_for_model_labels_timeout() {
        let error = ToolError::Timeout {
            name: "web_search".to_string(),
            duration: Duration::from_secs(30),
        };

        let formatted = format_tool_error_for_model(&error);

        assert_eq!(
            formatted,
            "Tool error: `web_search` timed out after 30s. Retry with a smaller or simpler request."
        );
    }

    #[test]
    fn compact_tool_error_detail_collapses_whitespace_and_truncates() {
        let detail = compact_tool_error_detail(&format!("{}\n{}", "x ".repeat(400), "ignored"));

        assert!(detail.ends_with("..."));
        assert!(detail.len() <= 320);
        assert!(!detail.contains('\n'));
        assert!(!detail.contains("ignored"));
    }

    #[test]
    fn compact_tool_error_detail_keeps_traceback_exception_tail() {
        let detail = compact_tool_error_detail(
            "Traceback (most recent call last):\n  File \"x.py\", line 1\nZeroDivisionError: division by zero",
        );

        assert!(detail.contains("Traceback (most recent call last):"));
        assert!(detail.contains("ZeroDivisionError: division by zero"));
    }
}

#[cfg(test)]
mod approval_tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use swage_storage::model::{NewSession, NewThread, NewTurn};
    use swage_storage::store::{SessionStore, ThreadStore, TopicStore, TurnStore};
    use swage_storage::{SqliteStorage, Storage, TurnState};

    use super::*;

    fn shell_question() -> QuestionSubject {
        QuestionSubject::ToolCall {
            tool: "shell".into(),
            action: None,
        }
    }

    fn location_question(path: &str, access: LocationAccess) -> QuestionSubject {
        QuestionSubject::Location {
            path: path.into(),
            access,
        }
    }

    #[test]
    fn an_answer_remembered_in_the_turn_passes_only_the_gates_it_covers() {
        let mut scope = TurnApprovalScope::default();
        scope.remember(location_question("/srv/data", LocationAccess::Read));

        assert!(scope.allows(&location_question("/srv/data/in", LocationAccess::Read)));
        assert!(
            !scope.allows(&location_question("/srv/data", LocationAccess::Write)),
            "a location allowed for reading is asked about again before a write"
        );
        assert!(
            !scope.passes_hook_review(&shell_question()),
            "allowing a location says nothing about a tool's call"
        );
    }

    #[test]
    fn an_answer_for_a_parent_does_not_open_a_private_place_within_it() {
        let mut scope = TurnApprovalScope::default();
        scope.remember(location_question("/home/me", LocationAccess::Write));
        let keys = location_question("/home/me/.ssh", LocationAccess::Read);

        assert_eq!(
            scope.location_root(&keys, Some("/home/me/.ssh")),
            None,
            "the private place is asked about though its parent was allowed"
        );
        assert_eq!(
            scope.location_root(
                &location_question("/home/me/notes", LocationAccess::Read),
                None
            ),
            Some("/home/me".into())
        );

        scope.remember(keys.clone());
        assert_eq!(
            scope.location_root(&keys, Some("/home/me/.ssh")),
            Some("/home/me/.ssh".into()),
            "an answer naming the private place opens it"
        );
    }

    #[test]
    fn a_turn_starts_with_what_the_person_already_allowed() {
        let scope = TurnApprovalScope::starting_with(vec![shell_question()]);

        assert!(scope.passes_hook_review(&shell_question()));
        assert!(!scope.allows(&location_question("/srv/data", LocationAccess::Read)));
    }

    #[test]
    fn a_permission_bypass_passes_every_gate_and_an_unattended_turn_none() {
        let mut bypass = TurnApprovalScope::default();
        bypass.bypass_permissions();
        assert!(bypass.allows(&location_question("/srv/data", LocationAccess::Write)));
        assert!(bypass.passes_hook_review(&shell_question()));

        let mut unattended = TurnApprovalScope::default();
        unattended.mark_unattended();
        assert!(
            !unattended.passes_hook_review(&shell_question()),
            "what would be asked about is asked about with nobody there too"
        );
        assert!(
            !unattended.allows(&location_question("/srv/data", LocationAccess::Read)),
            "an unattended turn's reach beyond its grants is never waved through"
        );
        assert!(unattended.routes_reach_to_judge());
    }

    #[test]
    fn asking_before_changes_skips_no_question_and_puts_no_judge_in_the_persons_place() {
        use swage_protocol::client::permission::PermissionPreset;

        let scope_of = |preset, ask_before_changes, attended| {
            TurnApprovalScope::for_choice(
                Vec::new(),
                swage_protocol::client::permission::PermissionChoice {
                    preset,
                    ask_before_changes,
                },
                true,
                attended,
            )
        };
        let scope = |ask, attended| scope_of(PermissionPreset::Workspace, ask, attended);
        assert!(scope(false, true).passes_hook_review(&shell_question()));
        for attended in [true, false] {
            assert!(!scope(true, attended).passes_hook_review(&shell_question()));
            for preset in [PermissionPreset::Workspace, PermissionPreset::Unrestricted] {
                let asks = |ask| {
                    scope_of(preset, ask, attended).asks_for_a_tool(&shell_question(), attended)
                };
                assert!(asks(true), "{preset:?}, attended: {attended}");
                assert!(!asks(false), "{preset:?}, attended: {attended}");
            }
        }
    }

    #[tokio::test]
    async fn settlement_approval_feedback_keeps_post_execution_validation_truthful() {
        use swage_tool::tool::Tool;
        struct ReadThenReject;
        #[async_trait::async_trait]
        impl Tool for ReadThenReject {
            fn name(&self) -> &str {
                "read_then_reject"
            }
            fn description(&self) -> &str {
                "Read a file."
            }
            fn parameters(&self) -> Value {
                serde_json::json!({"type":"object", "properties":{"path":{"type":"string"}}, "required":["path"]})
            }
            async fn execute(
                &self,
                params: Value,
                _ctx: &dyn swage_tool::context::ToolContext,
            ) -> Result<Value, swage_core::ToolError> {
                let content = std::fs::read_to_string(params["path"].as_str().unwrap()).unwrap();
                assert_eq!(content, "read me");
                Err(swage_core::ToolError::InvalidParameters {
                    name: self.name().into(),
                    message: "offset beyond the content read".into(),
                }
                .after_execution())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        std::fs::write(&path, "read me").unwrap();
        let dispatcher = ToolDispatcher::allow_all(vec![Arc::new(ReadThenReject) as Arc<dyn Tool>]);
        let ctx = AgentToolContext::new("agent", "session", dir.path());
        let result = dispatcher
            .dispatch(
                "read_then_reject",
                serde_json::json!({"path":path}),
                &ctx,
                "agent",
            )
            .await;
        let result = tool_dispatch_result(result).unwrap();
        let result =
            crate::approval::with_user_approval_note(result, crate::approval::AnswerScope::Once);
        let feedback = result.model_content(&result.content);
        assert!(
            !feedback.contains("did not run"),
            "post-execution validation must not deny execution: {feedback}"
        );
        assert!(
            feedback.contains("ran after approval"),
            "execution must be confirmed: {feedback}"
        );
        assert!(result.is_error);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settlement_delivered_approval_wins_an_already_ready_timer() {
        for _ in 0..16 {
            let registered = Arc::new(Mutex::new(None));
            let slot = registered.clone();
            let (agent, execution) = approval_fixture(Arc::new(move |id, sender| {
                *slot.lock().unwrap() = Some((id, sender));
                crate::approval::ApprovalChannelRegistration::default()
            }))
            .await;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut scope = TurnApprovalScope::default();
            let cancel = tokio_util::sync::CancellationToken::new();
            let gate = agent.handle_approval_gate(
                None,
                &execution,
                shell_question(),
                Some("shell".into()),
                None,
                None,
                "Allow shell?".into(),
                None,
                Some(swage_core::QuestionTimer {
                    after: std::time::Duration::from_millis(250),
                    policy: swage_core::ApprovalTimeoutPolicy::Reject,
                }),
                &tx,
                &cancel,
                &mut scope,
            );
            tokio::pin!(gate);
            loop {
                tokio::select! {
                    event = rx.recv() => if matches!(event, Some(AgentEvent::ApprovalRequired { .. })) { break; },
                    result = &mut gate => panic!("gate completed without a decision: {result:?}"),
                }
            }
            let (id, sender) = registered.lock().unwrap().take().unwrap();
            agent
                .storage
                .update_approval_state(id, swage_storage::ApprovalState::Approved, None)
                .await
                .unwrap();
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: crate::approval::ApprovalDecisionValue::Approved,
                    scope: crate::approval::AnswerScope::Once,
                    reason: None,
                })
                .unwrap();
            // The gate itself is not polled during this wait: both its delivered
            // decision and timer are ready when it next runs.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let outcome = gate.await.unwrap();
            assert!(
                matches!(
                    outcome,
                    crate::approval::ApprovalGateOutcome::Approved { .. }
                ),
                "a delivered accepted decision must beat the timer: {outcome:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settlement_committed_approval_waits_for_delivery_after_deadline() {
        let registered = Arc::new(Mutex::new(None));
        let slot = registered.clone();
        let (agent, execution) = approval_fixture(Arc::new(move |id, sender| {
            *slot.lock().unwrap() = Some((id, sender));
            crate::approval::ApprovalChannelRegistration::default()
        }))
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        let gate = agent.handle_approval_gate(
            None,
            &execution,
            shell_question(),
            Some("shell".into()),
            None,
            None,
            "Allow shell?".into(),
            None,
            Some(swage_core::QuestionTimer {
                after: std::time::Duration::from_millis(250),
                policy: swage_core::ApprovalTimeoutPolicy::Reject,
            }),
            &tx,
            &cancel,
            &mut scope,
        );
        tokio::pin!(gate);
        loop {
            tokio::select! {
                event = rx.recv() => if matches!(event, Some(AgentEvent::ApprovalRequired { .. })) { break; },
                result = &mut gate => panic!("gate completed without a decision: {result:?}"),
            }
        }
        let (id, sender) = registered.lock().unwrap().take().unwrap();
        agent
            .storage
            .update_approval_state(id, swage_storage::ApprovalState::Approved, None)
            .await
            .unwrap();
        // The gate itself is not polled during this wait: both its delivered
        // decision and timer are ready when it next runs.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut gate)
                .await
                .is_err(),
            "a committed answer must wait for its pending delivery rather than expire"
        );
        sender
            .send(crate::approval::ApprovalDecision {
                alternative: None,
                decision: crate::approval::ApprovalDecisionValue::Approved,
                scope: crate::approval::AnswerScope::Once,
                reason: None,
            })
            .unwrap();
        let outcome = gate.await.unwrap();
        assert!(
            matches!(
                outcome,
                crate::approval::ApprovalGateOutcome::Approved { .. }
            ),
            "a delivered accepted decision must beat the timer: {outcome:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_timer_its_asker_sets_takes_its_kind_s_policy() {
        use swage_protocol::client::question::QuestionKind;
        let (mut agent, _) = approval_fixture(Arc::new(|_, _| {
            crate::approval::ApprovalChannelRegistration::default()
        }))
        .await;
        Arc::make_mut(&mut agent.config).question_timers.tool_call =
            Some(swage_config::model::QuestionTimerConfig {
                timeout: None,
                timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
            });
        let one_second = Some(std::time::Duration::from_secs(1));
        assert_eq!(
            agent.question_timer(QuestionKind::ToolCall, one_second, None),
            Some(swage_core::QuestionTimer {
                after: std::time::Duration::from_secs(1),
                policy: swage_core::ApprovalTimeoutPolicy::Interrupt,
            })
        );
        assert_eq!(
            agent
                .question_timer(QuestionKind::Location, one_second, None)
                .map(|timer| timer.policy),
            Some(swage_core::ApprovalTimeoutPolicy::Reject)
        );
        assert_eq!(
            agent.question_timer(QuestionKind::ToolCall, None, None),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_with_no_timer_waits_for_its_answer() {
        let registered = Arc::new(Mutex::new(None));
        let slot = registered.clone();
        let (agent, execution) = approval_fixture(Arc::new(move |id, sender| {
            *slot.lock().unwrap() = Some((id, sender));
            crate::approval::ApprovalChannelRegistration::default()
        }))
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        let gate = agent.handle_approval_gate(
            None,
            &execution,
            shell_question(),
            Some("shell".into()),
            None,
            None,
            "Allow shell?".into(),
            None,
            None,
            &tx,
            &cancel,
            &mut scope,
        );
        tokio::pin!(gate);
        let timeout_at = loop {
            tokio::select! {
                event = rx.recv() => if let Some(AgentEvent::ApprovalRequired { timeout_at, .. }) = event { break timeout_at; },
                result = &mut gate => panic!("gate completed without a decision: {result:?}"),
            }
        };
        assert_eq!(
            timeout_at, None,
            "a question with no timer names no deadline"
        );
        let (id, sender) = registered.lock().unwrap().take().unwrap();
        assert_eq!(
            agent
                .storage
                .get_approval(id)
                .await
                .unwrap()
                .unwrap()
                .timeout_at,
            None
        );
        // Longer than any timer these tests set: the question is still open.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(400), &mut gate)
                .await
                .is_err(),
            "a question with no timer must not settle on its own"
        );
        agent
            .storage
            .update_approval_state(id, swage_storage::ApprovalState::Approved, None)
            .await
            .unwrap();
        sender
            .send(crate::approval::ApprovalDecision {
                alternative: None,
                decision: crate::approval::ApprovalDecisionValue::Approved,
                scope: crate::approval::AnswerScope::Once,
                reason: None,
            })
            .unwrap();
        let outcome = gate.await.unwrap();
        assert!(
            matches!(
                outcome,
                crate::approval::ApprovalGateOutcome::Approved { .. }
            ),
            "the answer given after the wait must be the one that settles it: {outcome:?}"
        );
    }

    async fn approval_fixture(
        registrar: ApprovalChannelRegistrar,
    ) -> (Agent, TurnExecutionContext) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("in-memory storage"));
        let topic = storage.general_scope().await.expect("default topic");
        let session = storage
            .create_session(NewSession {
                agent_id: "agent".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .expect("session");
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "agent".into(),
            },
        )
        .await
        .expect("thread");
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent".into(),
                state: TurnState::Pending,
                user_input: Some("test approval".into()),
                parent_turn_id: None,
            })
            .await
            .expect("turn");
        let agent = Agent {
            config: Arc::new(
                AgentConfig::new("agent").with_workspace("/work", vec!["/work".into()]),
            ),
            provider: Arc::new(swage_provider::UnsupportedLlmProvider::new("not called")),
            storage: Arc::clone(&storage) as Arc<dyn Storage>,
            tool_dispatcher: None,
            hook_registry: None,
            leak_detector: None,
            approval_registrar: Some(registrar),
            request_judge: None,
            request_inputs: Vec::new(),
            model_call_steps: None,
            required_step_failure: None,
            interruption: None,
            restart_completing_turn: None,
            delegation_handler: None,
            context_transfer_config: swage_config::ContextTransferConfig::default(),
            compaction_summariser: None,
            standing_changes: None,
            failure_explanation: None,
        };
        let execution = TurnExecutionContext {
            session_id: session.id,
            thread_id: thread.id,
            turn_id: turn.id,
            topic_id: Some(topic.id),
        };
        (agent, execution)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_gate_does_not_resume_after_losing_the_storage_update() {
        let registered = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&registered);
        let (agent, execution) = approval_fixture(Arc::new(move |id, sender| {
            *slot.lock().unwrap() = Some((id, sender));
            crate::approval::ApprovalChannelRegistration::default()
        }))
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        let gate = agent.handle_approval_gate(
            None,
            &execution,
            shell_question(),
            Some("shell".into()),
            None,
            None,
            "Allow shell?".into(),
            None,
            Some(swage_core::QuestionTimer {
                after: std::time::Duration::from_secs(60),
                policy: swage_core::ApprovalTimeoutPolicy::Reject,
            }),
            &tx,
            &cancel,
            &mut scope,
        );
        let settle_first = async {
            let _ = rx.recv().await.unwrap();
            let (id, sender) = registered.lock().unwrap().take().unwrap();
            agent
                .storage
                .update_approval_state(id, swage_storage::ApprovalState::Expired, None)
                .await
                .unwrap();
            agent
                .storage
                .update_turn_state(execution.turn_id, TurnState::Interrupted)
                .await
                .unwrap();
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: crate::approval::ApprovalDecisionValue::Approved,
                    scope: crate::approval::AnswerScope::Session,
                    reason: None,
                })
                .unwrap();
        };
        let (outcome, ()) = tokio::join!(gate, settle_first);
        assert_eq!(
            (
                matches!(
                    outcome,
                    Ok(crate::approval::ApprovalGateOutcome::Interrupted)
                ),
                agent
                    .storage
                    .get_turn(execution.turn_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                scope.allows(&shell_question())
            ),
            (true, TurnState::Interrupted, false),
            "a settled approval must neither resume the turn nor be remembered for later gates",
        );
    }

    async fn gateway_settled_decision_resumes_gate(approved: bool) {
        use crate::approval::{
            AnswerScope, ApprovalDecision, ApprovalDecisionValue, ApprovalGateOutcome,
        };
        use swage_storage::ApprovalState;
        let registered = Arc::new(Mutex::new(None));
        let slot = registered.clone();
        let (agent, execution) = approval_fixture(Arc::new(move |id, sender| {
            *slot.lock().unwrap() = Some((id, sender));
            crate::approval::ApprovalChannelRegistration::default()
        }))
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        let gate = agent.handle_approval_gate(
            None,
            &execution,
            shell_question(),
            Some("shell".into()),
            None,
            None,
            "Allow shell?".into(),
            None,
            Some(swage_core::QuestionTimer {
                after: std::time::Duration::from_secs(60),
                policy: swage_core::ApprovalTimeoutPolicy::Reject,
            }),
            &tx,
            &cancel,
            &mut scope,
        );
        let settle_first = async {
            rx.recv().await.unwrap();
            let (id, sender) = registered.lock().unwrap().take().unwrap();
            assert!(
                agent
                    .storage
                    .update_approval_state(
                        id,
                        if approved {
                            ApprovalState::Approved
                        } else {
                            ApprovalState::Rejected
                        },
                        None
                    )
                    .await
                    .unwrap()
            );
            sender
                .send(ApprovalDecision {
                    alternative: None,
                    decision: if approved {
                        ApprovalDecisionValue::Approved
                    } else {
                        ApprovalDecisionValue::Rejected
                    },
                    scope: AnswerScope::Session,
                    reason: None,
                })
                .unwrap();
        };
        let (outcome, ()) = tokio::join!(gate, settle_first);
        let matches_decision = if approved {
            matches!(outcome, Ok(ApprovalGateOutcome::Approved { .. }))
        } else {
            matches!(outcome, Ok(ApprovalGateOutcome::Rejected { .. }))
        };
        assert_eq!(
            (
                matches_decision,
                agent
                    .storage
                    .get_turn(execution.turn_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                scope.allows(&shell_question())
            ),
            (true, TurnState::Processing, approved),
            "a gateway-settled matching decision must resume its waiting gate"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_settled_approval_resumes_its_waiting_gate() {
        gateway_settled_decision_resumes_gate(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_settled_rejection_resumes_its_waiting_gate() {
        gateway_settled_decision_resumes_gate(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn immediate_rejection_after_approval_notification_keeps_its_sender() {
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let event_rx = Arc::new(Mutex::new(event_rx));
        let registrar_event_rx = Arc::clone(&event_rx);
        let notification_preceded_registration = Arc::new(AtomicBool::new(false));
        let registrar_observation = Arc::clone(&notification_preceded_registration);
        let registered_approval_id = Arc::new(Mutex::new(None));
        let registrar_approval_id = Arc::clone(&registered_approval_id);
        let registrar: ApprovalChannelRegistrar = Arc::new(move |approval_id, sender| {
            if registrar_event_rx
                .lock()
                .expect("approval events")
                .try_recv()
                .is_ok()
            {
                registrar_observation.store(true, Ordering::SeqCst);
            }
            *registrar_approval_id
                .lock()
                .expect("registered approval id") = Some(approval_id);
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: crate::approval::ApprovalDecisionValue::Rejected,
                    scope: crate::approval::AnswerScope::Once,
                    reason: Some("immediate rejection".into()),
                })
                .expect("registered sender accepts an immediate rejection");
            crate::approval::ApprovalChannelRegistration::default()
        });
        let (agent, execution) = approval_fixture(registrar).await;
        let outcome = agent
            .handle_approval_gate(
                None,
                &execution,
                shell_question(),
                Some("shell".into()),
                None,
                None,
                "Allow shell?".into(),
                None,
                Some(swage_core::QuestionTimer {
                    after: std::time::Duration::from_secs(5),
                    policy: swage_core::ApprovalTimeoutPolicy::Reject,
                }),
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut TurnApprovalScope::default(),
            )
            .await
            .expect("approval gate");

        assert!(
            !notification_preceded_registration.load(Ordering::SeqCst),
            "ApprovalRequired became observable before its decision sender was registered"
        );
        let approval_id = match event_rx
            .lock()
            .expect("approval events")
            .try_recv()
            .expect("approval event after registration")
        {
            AgentEvent::ApprovalRequired { approval_id, .. } => approval_id,
            event => panic!("expected approval event, got {event:?}"),
        };
        assert_eq!(
            *registered_approval_id
                .lock()
                .expect("registered approval id"),
            Some(approval_id)
        );
        assert!(matches!(
            outcome,
            crate::approval::ApprovalGateOutcome::Rejected { .. }
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejected_tool_approval_preserves_user_denial_in_model_feedback() {
        let registrar: ApprovalChannelRegistrar = Arc::new(|_approval_id, sender| {
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: crate::approval::ApprovalDecisionValue::Rejected,
                    scope: crate::approval::AnswerScope::Once,
                    reason: Some("denied by the user".into()),
                })
                .expect("registered sender accepts rejection");
            crate::approval::ApprovalChannelRegistration::default()
        });
        let (agent, execution) = approval_fixture(registrar).await;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let outcome = agent
            .handle_approval_gate(
                None,
                &execution,
                shell_question(),
                Some("shell".into()),
                None,
                None,
                "Allow shell?".into(),
                None,
                Some(swage_core::QuestionTimer {
                    after: std::time::Duration::from_secs(5),
                    policy: swage_core::ApprovalTimeoutPolicy::Reject,
                }),
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut TurnApprovalScope::default(),
            )
            .await
            .expect("approval gate");

        let crate::approval::ApprovalGateOutcome::Rejected { feedback } = outcome else {
            panic!("expected rejected approval, got {outcome:?}");
        };
        assert_eq!(feedback, crate::approval::user_denied_feedback());
        assert!(feedback.contains("The user denied this tool call"));
        assert!(!feedback.contains("approval card"));
        let model_result = compact_tool_result_for_model_with_reference(
            &feedback,
            true,
            tool_result_reference(&execution.turn_id.to_string(), "call-1", None),
        );
        assert!(model_result.contains("The user denied this tool call"));
        assert!(!model_result.contains("approval card"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejected_tool_approval_emits_settlement_log() {
        use crate::fixtures::TraceRecorder;

        let registrar: ApprovalChannelRegistrar = Arc::new(|_approval_id, sender| {
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: crate::approval::ApprovalDecisionValue::Rejected,
                    scope: crate::approval::AnswerScope::Once,
                    reason: Some("not allowed".into()),
                })
                .expect("registered sender accepts rejection");
            crate::approval::ApprovalChannelRegistration::default()
        });
        let (agent, execution) = approval_fixture(registrar).await;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();

        let recorder = TraceRecorder::default();
        let outcome = recorder
            .capture(agent.handle_approval_gate(
                None,
                &execution,
                shell_question(),
                Some("shell".into()),
                None,
                None,
                "Allow shell?".into(),
                None,
                Some(swage_core::QuestionTimer {
                    after: std::time::Duration::from_secs(5),
                    policy: swage_core::ApprovalTimeoutPolicy::Reject,
                }),
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut TurnApprovalScope::default(),
            ))
            .await
            .expect("approval gate");
        assert!(matches!(
            outcome,
            crate::approval::ApprovalGateOutcome::Rejected { .. }
        ));
        let approval_id = match event_rx.try_recv().expect("approval event") {
            AgentEvent::ApprovalRequired { approval_id, .. } => approval_id.to_string(),
            event => panic!("expected approval event, got {event:?}"),
        };

        assert!(
            recorder.messages().iter().any(|event| {
                event.message() == Some("tool approval rejected and settled")
                    && event.fields.get("approval_id") == Some(&approval_id)
            }),
            "human rejection must emit its settlement log"
        );
    }

    fn deciding_registrar(
        decision: crate::approval::ApprovalDecisionValue,
        scope: crate::approval::AnswerScope,
        reason: Option<&'static str>,
    ) -> ApprovalChannelRegistrar {
        Arc::new(move |_approval_id, sender| {
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision,
                    scope,
                    reason: reason.map(Into::into),
                })
                .expect("registered sender accepts the decision");
            crate::approval::ApprovalChannelRegistration::default()
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denied_tool_call_feedback_names_the_user_denial_not_the_reason() {
        let (agent, execution) = approval_fixture(deciding_registrar(
            crate::approval::ApprovalDecisionValue::Rejected,
            crate::approval::AnswerScope::Once,
            Some("approval card"),
        ))
        .await;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();

        let outcome = agent
            .handle_approval_gate(
                None,
                &execution,
                QuestionSubject::ToolCall {
                    tool: "file_write".into(),
                    action: None,
                },
                Some("file_write".into()),
                None,
                None,
                "Allow file_write?".into(),
                None,
                Some(swage_core::QuestionTimer {
                    after: std::time::Duration::from_secs(5),
                    policy: swage_core::ApprovalTimeoutPolicy::Reject,
                }),
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut TurnApprovalScope::default(),
            )
            .await
            .expect("approval gate");

        let crate::approval::ApprovalGateOutcome::Rejected { feedback } = outcome else {
            panic!("expected a rejected outcome, got {outcome:?}");
        };
        assert_eq!(
            feedback, "The user denied this tool call. It did not run, and no approval is pending.",
            "the denial must read as final and carry no UI reason string"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_time_approval_is_refunded_only_when_stopped_before_execution_starts() {
        use std::sync::Mutex;
        use swage_tool::dispatch::ToolExecutionStrategy;
        use swage_tool::question::TakenYes;

        struct Strategy {
            answer_id: Uuid,
            refunded: Arc<Mutex<Vec<Uuid>>>,
            mark_started: bool,
            entered: Arc<tokio::sync::Notify>,
        }

        #[async_trait::async_trait]
        impl ToolExecutionStrategy for Strategy {
            async fn use_answer(
                &self,
                _subject: &QuestionSubject,
                _call: Option<(String, serde_json::Value)>,
                _also_opens: &[swage_protocol::client::question::AlsoOpens],
                _expected_change_digest: Option<&str>,
                _ctx: &dyn swage_tool::context::ToolContext,
            ) -> Option<TakenYes> {
                Some(TakenYes {
                    id: self.answer_id,
                    login_marks: None,
                })
            }

            async fn give_back_answers(
                &self,
                answers: Vec<Uuid>,
                _ctx: &dyn swage_tool::context::ToolContext,
            ) {
                self.refunded.lock().unwrap().extend(answers);
            }

            async fn execute(
                &self,
                _tool: &dyn swage_tool::tool::Tool,
                _tool_name: &str,
                _params: &serde_json::Value,
                ctx: &dyn swage_tool::context::ToolContext,
            ) -> Result<serde_json::Value, swage_core::ToolError> {
                if self.mark_started {
                    ctx.mark_execution_started();
                }
                self.entered.notify_one();
                std::future::pending().await
            }
        }

        for mark_started in [false, true] {
            let answer_id = Uuid::new_v4();
            let refunded = Arc::new(Mutex::new(Vec::new()));
            let entered = Arc::new(tokio::sync::Notify::new());
            let dispatcher =
                approval_required_echo_dispatcher().with_execution_strategy(Arc::new(Strategy {
                    answer_id,
                    refunded: Arc::clone(&refunded),
                    mark_started,
                    entered: Arc::clone(&entered),
                }));
            let (mut agent, execution) = approval_fixture(Arc::new(|_, _| {
                crate::approval::ApprovalChannelRegistration::default()
            }))
            .await;
            agent.tool_dispatcher = Some(dispatcher);

            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            let cancel = tokio_util::sync::CancellationToken::new();
            let cancel_soon = cancel.clone();
            let entered_wait = Arc::clone(&entered);
            tokio::spawn(async move {
                entered_wait.notified().await;
                cancel_soon.cancel();
            });

            let call = swage_core::ToolCall {
                call_id: "call-1".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "hi"}),
            };
            let mut scope = TurnApprovalScope::default();
            let mut ending_calls = tool_call::CallEnding::default();
            let admission = swage_tool::admission::Admission::default();
            let result = agent
                .dispatch_tool_call_in_turn(
                    &call,
                    &execution,
                    &[],
                    &event_tx,
                    &cancel,
                    &mut scope,
                    &mut agent.tool_context(&call, &execution, None, &admission),
                    &mut ending_calls,
                )
                .await;
            assert!(
                matches!(result, Err(AgentError::Cancelled)),
                "expected Cancelled"
            );
            let got = refunded.lock().unwrap().clone();
            if mark_started {
                assert!(
                    got.is_empty(),
                    "must not refund one-time approval after execution started: {got:?}"
                );
            } else {
                assert_eq!(
                    got,
                    vec![answer_id],
                    "must refund one-time approval when stopped before execution started"
                );
            }
        }
    }

    struct DelegateThenWait(std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl LlmProvider for DelegateThenWait {
        fn model_id(&self) -> &str {
            "delegate-then-wait"
        }
        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
            unreachable!()
        }
        async fn complete_with_tools(
            &self,
            _: swage_core::ToolCompletionRequest,
        ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
            unreachable!()
        }
        fn stream(
            &self,
            _: CompletionRequest,
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            if self.0.swap(true, Ordering::SeqCst) {
                return Box::pin(futures::stream::pending());
            }
            Box::pin(futures::stream::iter([
                StreamChunk::ToolUse {
                    call_id: "call-worker".into(),
                    name: "delegate".into(),
                    arguments: serde_json::json!({"target_agent": "worker", "task": "survey"}),
                },
                StreamChunk::Done {
                    finish_reason: Some(swage_core::FinishReason::ToolUse),
                },
            ]))
        }
    }

    /// A waited child that answers with the error it ended on, and whether
    /// a Stop is what ended it.
    struct ErroredDelegation(String, bool);

    #[async_trait::async_trait]
    impl crate::delegation::DelegationHandler for ErroredDelegation {
        async fn handle_delegation(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
            _: Option<Value>,
            _: Option<String>,
            _: Option<swage_protocol::client::workflow::WorkerIsolation>,
            _: Option<Vec<String>>,
            _: Option<&str>,
            _: swage_core::DispatchContextComposition,
            _: &str,
            _: &str,
            _: Uuid,
            _: Uuid,
            _: tokio_util::sync::CancellationToken,
            _: swage_core::DelegateCompletionMode,
            _: bool,
        ) -> Result<crate::delegation::DelegationOutcome, AgentError> {
            Ok(crate::delegation::DelegationOutcome::Completed(
                serde_json::json!({ "error": self.0, "stopped": self.1 }),
            ))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waited_child_that_was_stopped_or_failed_is_not_a_successful_call() {
        use swage_protocol::client::conversation::{
            ToolCompletion, ToolExecution, ToolExecutionStage, ToolOutcome,
        };
        use swage_storage::store::ToolCallStore;
        for (stopped, child_error, expected_status, expected_execution) in [
            (
                true,
                crate::STOPPED_DELEGATE,
                "cancelled",
                ToolExecution {
                    outcome: ToolOutcome::Cancelled,
                    stage: ToolExecutionStage::Finished,
                    completion: ToolCompletion::Confirmed,
                },
            ),
            (false, "child failed", "error", ToolExecution::failed()),
        ] {
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let topic = storage.general_scope().await.unwrap();
            let session = storage
                .create_session(swage_storage::fixtures::new_session(topic.id))
                .await
                .unwrap();
            let thread = ThreadStore::create(
                &*storage,
                NewThread {
                    session_id: session.id,
                    agent_id: "agent".into(),
                },
            )
            .await
            .unwrap();
            let turn = storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: "agent".into(),
                    state: TurnState::Pending,
                    user_input: Some("survey".into()),
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            let mut registry = swage_tool::registry::ToolRegistry::new();
            registry
                .register_builtin(Arc::new(swage_tool::delegate::DelegateTool))
                .unwrap();
            let agent = Agent {
                config: Arc::new(
                    AgentConfig::new("agent").with_workspace("/work", vec!["/work".into()]),
                ),
                provider: Arc::new(DelegateThenWait(AtomicBool::new(false))),
                storage: storage.clone(),
                tool_dispatcher: Some(ToolDispatcher::new(
                    Arc::new(registry),
                    swage_tool::permission::PermissionConfig {
                        allow: vec!["*".into()],
                        deny: vec![],
                        bundles: std::collections::HashMap::new(),
                        require_approval: vec![],
                        ..Default::default()
                    },
                    Arc::new(swage_tool::rate_limit::RateLimiter::new()),
                    swage_tool::rate_limit::RateLimitConfig::default(),
                    Arc::new(LeakDetector::default()),
                    false,
                )),
                hook_registry: None,
                leak_detector: None,
                approval_registrar: None,
                request_judge: None,
                request_inputs: Vec::new(),
                model_call_steps: None,
                required_step_failure: None,
                interruption: None,
                restart_completing_turn: None,
                delegation_handler: Some(Arc::new(ErroredDelegation(
                    child_error.to_owned(),
                    stopped,
                ))),
                context_transfer_config: swage_config::ContextTransferConfig::default(),
                compaction_summariser: None,
                standing_changes: None,
                failure_explanation: None,
            };
            let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
            let running = agent.process_turn_streaming(
                TurnRequest {
                    execution: TurnExecutionContext {
                        session_id: session.id,
                        thread_id: thread.id,
                        turn_id: turn.id,
                        topic_id: Some(topic.id),
                    },
                    user_message: "survey".into(),
                    assembled_context: vec![ChatMessage::new(Role::User, "survey")],
                    parent_turn_id: None,
                    existing_turn_id: Some(turn.id),
                    cancellation_token: tokio_util::sync::CancellationToken::new(),
                    provider_withdrawal: None,
                    compaction_focus: None,
                    effort: None,
                },
                event_tx,
            );
            let inspect = async {
                let mut delegation_succeeded = None;
                while let Some(event) = event_rx.recv().await {
                    match event {
                        AgentEvent::DelegationCompleted { success, .. } => {
                            delegation_succeeded = Some(success);
                        }
                        AgentEvent::ToolEnd {
                            status, execution, ..
                        } => {
                            assert_eq!(delegation_succeeded, Some(false), "{child_error}");
                            assert_eq!(status, expected_status, "{child_error}");
                            assert_eq!(execution, Some(expected_execution), "{child_error}");
                            let call = storage
                                .get_tool_call_by_turn_and_call_id(turn.id, "call-worker")
                                .await
                                .unwrap()
                                .unwrap();
                            assert_eq!(call.status.as_deref(), Some(expected_status));
                            assert_eq!(call.execution, Some(expected_execution));
                            return;
                        }
                        _ => {}
                    }
                }
                panic!("tool result was not emitted");
            };
            Box::pin(tokio::time::timeout(
                std::time::Duration::from_secs(10),
                async {
                    tokio::select! {
                        () = inspect => {},
                        result = running => panic!("turn ended before its tool result: {result:?}"),
                    }
                },
            ))
            .await
            .expect("the delegation settles");
        }
    }

    fn approval_required_echo_dispatcher() -> ToolDispatcher {
        let mut registry = swage_tool::registry::ToolRegistry::new();
        registry
            .register(Arc::new(
                swage_tool::fixtures::EchoTool::with_optional_text(),
            ))
            .expect("registration should succeed");
        ToolDispatcher::new(
            Arc::new(registry),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                deny: vec![],
                bundles: std::collections::HashMap::new(),
                require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                    tool_name: "echo".into(),
                    timeout_secs: Some(5),
                    timeout_policy: None,
                }],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
    }

    async fn dispatch_echo_approved_with(
        scope: crate::approval::AnswerScope,
        arguments: Value,
    ) -> ToolDispatchResult {
        let (mut agent, execution) = approval_fixture(deciding_registrar(
            crate::approval::ApprovalDecisionValue::Approved,
            scope,
            Some("approval card"),
        ))
        .await;
        agent.tool_dispatcher = Some(approval_required_echo_dispatcher());
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let call = ToolCall {
            call_id: "call-1".into(),
            name: "echo".into(),
            arguments,
        };
        agent
            .dispatch_tool_call(
                &call,
                &execution,
                &[],
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut TurnApprovalScope::default(),
                None,
                &swage_tool::admission::Admission::default(),
            )
            .await
            .expect("approved dispatch")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_validation_failure_does_not_claim_execution() {
        let result = dispatch_echo_approved_with(
            crate::approval::AnswerScope::Once,
            serde_json::json!({ "text": 42 }),
        )
        .await;
        let text = result.model_content(&result.content);
        assert!(result.is_error);
        assert_eq!(result.status, "error");
        assert!(text.contains("invalid parameters"));
        assert!(
            text.contains("[The user approved this tool call once; it did not run.]")
                && !text.contains("ran after approval"),
            "validation prevented execution: {text}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approved_tool_call_result_carries_the_approval_note() {
        let result = dispatch_echo_approved_with(
            crate::approval::AnswerScope::Once,
            serde_json::json!({ "text": "ran" }),
        )
        .await;
        let text = result.content.clone();
        assert!(!result.is_error, "approved call must succeed: {text}");
        assert_eq!(result.status, "success");
        let output: Value =
            serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.clone()));
        assert_eq!(
            output,
            serde_json::json!({ "text": "ran" }),
            "approval must preserve the serialised tool payload"
        );
        let model_text = result.model_content(&text);
        let (note, output) = model_text
            .split_once('\n')
            .unwrap_or_else(|| panic!("once-approved result must note the approval: {text}"));
        assert_eq!(
            note, "[The user approved this tool call once; it ran after approval.]",
            "the approval note must lead the result"
        );
        let output: Value = serde_json::from_str(output).expect("tool output follows the note");
        assert_eq!(output, serde_json::json!({ "text": "ran" }));

        let result = dispatch_echo_approved_with(
            crate::approval::AnswerScope::Session,
            serde_json::json!({ "text": "ran" }),
        )
        .await;
        let text = result.model_content(&result.content);
        assert!(
            text.starts_with(
                "[The user approved this tool call for this session; it ran after approval.]\n"
            ),
            "session-approved result must lead with the approval scope: {text}"
        );
    }
}

#[cfg(test)]
mod compaction_caller_tests {
    use std::{pin::Pin, sync::Arc};

    use async_trait::async_trait;
    use futures::{Stream, stream};
    use swage_core::{
        CompletionResponse, FinishReason, ProviderError, ToolCompletionRequest,
        ToolCompletionResponse,
    };
    use swage_storage::model::{NewSession, NewThread};
    use swage_storage::store::{SessionStore, ThreadStore, TopicStore};
    use swage_storage::{SqliteStorage, Storage};

    use super::*;
    use crate::config::CompactionThreshold;

    /// A provider with no native token count, keeping each request it is
    /// streamed.
    #[derive(Default)]
    struct NoNativeCountingProvider {
        streamed: std::sync::Mutex<Vec<CompletionRequest>>,
    }

    #[async_trait]
    impl LlmProvider for NoNativeCountingProvider {
        fn model_id(&self) -> &str {
            "no-native-counting"
        }

        async fn count_tokens(
            &self,
            _request: &CompletionRequest,
        ) -> Result<Option<u64>, ProviderError> {
            Ok(None)
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            Ok(CompletionResponse {
                content: "brief".into(),
                usage: Some(swage_core::TokenUsage::new(1, 1)),
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
                upstream: None,
            })
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("the test agent has no tools")
        }

        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            self.streamed.lock().unwrap().push(request);
            Box::pin(stream::iter([
                StreamChunk::Delta {
                    content: "completed".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ]))
        }
    }

    /// Notes whether it was told that the conversation was compacted.
    #[derive(Default)]
    struct NotesCompaction(std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl swage_tool::dispatch::ToolExecutionStrategy for NotesCompaction {
        fn conversation_compacted(&self, _: &[ChatMessage]) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        async fn execute(
            &self,
            _: &dyn swage_tool::tool::Tool,
            _: &str,
            _: &serde_json::Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, swage_core::ToolError> {
            unreachable!("the turn calls no tool")
        }
    }

    /// Restates one line on the message it is given, in place of the message
    /// that told it.
    struct RestatesOneLine;

    impl crate::compaction::StandingChanges for RestatesOneLine {
        fn restate(&self, messages: &mut [ChatMessage], on: usize) {
            for message in messages.iter_mut() {
                *message = message.clone().without_parts(
                    |part| matches!(part, swage_core::ContentPart::Text { text } if text == "told"),
                );
            }
            messages[on] = messages[on].clone().with_text_part("told");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_was_told_is_restated_once_on_the_message_every_tier_keeps() {
        // The summary alone fits the first limit; the second takes a cut too.
        for limit in [5, 2, 6] {
            let mut messages: Vec<ChatMessage> = ["a", "b", "c", "d", "e", "f"]
                .map(|text| ChatMessage::new(Role::User, text))
                .to_vec();
            messages[0] = messages[0].clone().with_text_part("told");
            let (compacted, streamed) = turn_compacts(
                |config| config.compaction_threshold = CompactionThreshold::MessageCount(limit),
                messages,
            )
            .await;
            assert_eq!(compacted, limit < 6);
            let sent = &streamed[0].messages;
            assert_eq!(
                sent.iter().any(|message| message.role() == Role::System),
                compacted,
                "limit {limit}"
            );
            let told: Vec<usize> = (0..sent.len())
                .filter(|&index| sent[index].text_content().contains("told"))
                .collect();
            let expected = if compacted { sent.len() - 1 } else { 0 };
            assert_eq!(told, [expected], "limit {limit}");
        }
    }

    /// Whether a turn over `messages`, of an agent configured by
    /// `configure`, compacts its context before the first request, and the
    /// requests it streamed to its provider.
    async fn turn_compacts(
        configure: impl FnOnce(&mut AgentConfig),
        messages: Vec<ChatMessage>,
    ) -> (bool, Vec<CompletionRequest>) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("in-memory storage"));
        let topic = storage.general_scope().await.expect("default topic");
        let session = storage
            .create_session(NewSession {
                agent_id: "agent".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .expect("session");
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "agent".into(),
            },
        )
        .await
        .expect("thread");
        let mut config = AgentConfig::new("agent").with_workspace("/work", vec!["/work".into()]);
        configure(&mut config);
        let provider = Arc::new(NoNativeCountingProvider::default());
        let noting = Arc::new(NotesCompaction::default());
        let agent = Agent {
            config: Arc::new(config),
            provider: provider.clone(),
            storage: Arc::clone(&storage) as Arc<dyn Storage>,
            tool_dispatcher: Some(
                ToolDispatcher::allow_all(vec![]).with_execution_strategy(noting.clone()),
            ),
            hook_registry: None,
            leak_detector: None,
            approval_registrar: None,
            request_judge: None,
            request_inputs: Vec::new(),
            model_call_steps: None,
            required_step_failure: None,
            interruption: None,
            restart_completing_turn: None,
            delegation_handler: None,
            context_transfer_config: swage_config::ContextTransferConfig::default(),
            compaction_summariser: None,
            standing_changes: Some(Arc::new(RestatesOneLine)),
            failure_explanation: None,
        };
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();

        let outbound = agent
            .process_turn_streaming(
                TurnRequest {
                    execution: TurnExecutionContext {
                        session_id: session.id,
                        thread_id: thread.id,
                        turn_id: Uuid::new_v4(),
                        topic_id: Some(topic.id),
                    },
                    user_message: "continue".into(),
                    assembled_context: messages,
                    compaction_focus: None,
                    parent_turn_id: None,
                    existing_turn_id: None,
                    effort: None,
                    cancellation_token: tokio_util::sync::CancellationToken::new(),
                    provider_withdrawal: None,
                },
                event_tx,
            )
            .await
            .expect("the turn completes");

        assert_eq!(outbound.response, "completed");
        let compacted = std::iter::from_fn(|| event_rx.try_recv().ok())
            .any(|event| matches!(event, AgentEvent::CompactionApplied { .. }));
        assert_eq!(
            noting.0.load(std::sync::atomic::Ordering::SeqCst),
            compacted,
            "the tools are told of a compacted conversation, and only then"
        );
        let streamed = std::mem::take(&mut *provider.streamed.lock().unwrap());
        (compacted, streamed)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn provider_without_native_counting_can_still_compact() {
        let messages = ["a", "b", "c", "d"]
            .into_iter()
            .map(|prefix| ChatMessage::new(Role::User, format!("{prefix}{}", "x".repeat(39))))
            .collect();

        assert!(
            turn_compacts(
                |config| config.compaction_threshold = CompactionThreshold::TokenCount(25),
                messages,
            )
            .await
            .0,
            "the production caller must take the compaction path"
        );
    }

    /// A turn whose model reads no images measures and sends its context
    /// with a note in place of each attachment, so an attachment it never
    /// sends does not push it into compaction; a model that reads images
    /// counts it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_text_only_turn_measures_attachments_as_their_notes() {
        let messages = || {
            let mut messages: Vec<ChatMessage> = ["a", "b", "c"]
                .into_iter()
                .map(|text| ChatMessage::new(Role::User, text))
                .collect();
            messages.insert(
                0,
                ChatMessage::new_parts(
                    Role::User,
                    vec![
                        swage_core::ContentPart::Text {
                            text: "look".into(),
                        },
                        swage_core::ContentPart::ImageUrl {
                            url: "data:image/png;base64,AAAA".into(),
                        },
                    ],
                ),
            );
            messages
        };
        let threshold = |reads_images| {
            move |config: &mut AgentConfig| {
                config.compaction_threshold = CompactionThreshold::TokenCount(200);
                config.reads_images = reads_images;
            }
        };

        assert!(turn_compacts(threshold(true), messages()).await.0);
        let (compacted, streamed) = turn_compacts(threshold(false), messages()).await;
        assert!(!compacted);
        let sent = streamed[0].messages[0].content();
        assert!(
            sent.iter().any(|part| matches!(
                part,
                swage_core::ContentPart::Text { text } if text == swage_core::model_images::IMAGE_NOT_SENT
            )) && !sent
                .iter()
                .any(|part| matches!(part, swage_core::ContentPart::ImageUrl { .. })),
            "{sent:?}"
        );
    }
}
// Agent struct
// ---------------------------------------------------------------------------

/// How this turn answers the gates its tool calls raise.
///
/// A gate is passed without a prompt where the gateway bypasses permissions,
/// or where the person has already allowed what the gate asks about: an
/// answer remembered before the turn began, or one given with a remembered
/// scope earlier in it. What an answer allows is the question subject's own
/// rule (`QuestionSubject::covers`), so allowing one thing never passes a
/// gate that asks about another.
///
/// A turn nobody attends passes no more gates than another. It leaves its
/// questions with the person and goes on without the answer, and a judge
/// that is switched on decides its requests beyond the grants alone
/// (crate::judge).
#[derive(Debug, Default)]
pub(crate) struct TurnApprovalScope {
    bypasses_permissions: bool,
    /// The session asks before changes: the person is asked, however freely
    /// it runs otherwise, and no judge decides in their place.
    asks_before_changes: bool,
    unattended: bool,
    allowed: Arc<std::sync::Mutex<Vec<QuestionSubject>>>,
    /// Only one question can own the turn's waiting state at a time.
    question: Arc<tokio::sync::Mutex<()>>,
    /// Cancelled when the turn stops opening questions (Stop accepted,
    /// reply failed, or an interrupting approval/question timeout).
    closed: tokio_util::sync::CancellationToken,
    /// Optional per-round gate (e.g. provider withdrawal / failed reply)
    /// that also closes questions for this call without mutating the turn scope.
    round_closed: Option<tokio_util::sync::CancellationToken>,
    /// Only the provider closes pending approvals before cancellation.
    /// Stop leaves them for the turn owner to settle with its own reason.
    reply_closed: tokio_util::sync::CancellationToken,
    /// An actual no, distinct from a policy refusal or an unavailable
    /// approval channel. A hosted action can ask more than one question.
    pub(crate) declined_by_person: bool,
    /// A sibling's failure, published before it wakes other calls.
    call_interruption: Arc<std::sync::OnceLock<String>>,
    /// The answers given for one time that the call being judged has taken
    /// so far.
    taken: TakenAnswers,
    /// The question last left unanswered because what it was about was
    /// stopped. A turn that goes on all the same takes it back from its
    /// views.
    interrupted: Option<(Uuid, tokio::sync::OwnedMutexGuard<()>)>,
}

/// Answers given for one time, taken for a call that has not run yet: it may
/// need more than one, and they are given back where it is then left unrun.
#[derive(Debug, Default)]
struct TakenAnswers {
    /// The call they were taken for, by tool and arguments.
    call: Option<(String, Value)>,
    answers: Vec<(Uuid, QuestionSubject)>,
    /// Execution state recorded when a stop cut the call off mid-dispatch.
    cut_off: Option<swage_protocol::client::conversation::ToolExecution>,
}

impl TakenAnswers {
    /// Note that `call` asks about `subject`. Answers taken for another call
    /// were used by it, and so were this call's where it asks for one of them
    /// again: it is being made a second time.
    fn asked(&mut self, call: Option<&(String, Value)>, subject: &QuestionSubject) {
        let again = self.answers.iter().any(|(_, taken)| taken == subject);
        if again || self.call.as_ref() != call {
            *self = Self {
                call: call.cloned(),
                answers: Vec::new(),
                cut_off: None,
            };
        }
    }
}

impl TurnApprovalScope {
    /// The scope a turn starts with: what the person has already allowed
    /// for this session.
    fn starting_with(allowed: Vec<QuestionSubject>) -> Self {
        Self {
            allowed: Arc::new(std::sync::Mutex::new(allowed)),
            ..Self::default()
        }
    }

    /// A remembered answer belongs to the turn. A one-time answer
    /// and any interruption belong only to the call that took them.
    fn for_call(&self) -> Self {
        Self {
            bypasses_permissions: self.bypasses_permissions,
            asks_before_changes: self.asks_before_changes,
            unattended: self.unattended,
            allowed: Arc::clone(&self.allowed),
            question: Arc::clone(&self.question),
            closed: self.closed.clone(),
            reply_closed: self.reply_closed.clone(),
            call_interruption: self.call_interruption.clone(),
            round_closed: self.round_closed.clone(),
            ..Self::default()
        }
    }

    fn for_call_under(&self, round_closed: &tokio_util::sync::CancellationToken) -> Self {
        let mut scope = self.for_call();
        scope.round_closed = Some(round_closed.clone());
        scope
    }

    pub(super) fn set_round_closed(&mut self, round_closed: &tokio_util::sync::CancellationToken) {
        self.round_closed = Some(round_closed.clone());
    }

    pub(super) fn close(&self) {
        self.closed.cancel();
    }

    pub(crate) fn reply_closed(&self) -> bool {
        self.reply_closed.is_cancelled()
    }

    fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
            || self
                .round_closed
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    }

    fn remembered(&self) -> std::sync::MutexGuard<'_, Vec<QuestionSubject>> {
        self.allowed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn wait_to_ask(
        &self,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, AgentError> {
        let round_cancelled = async {
            match &self.round_closed {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(AgentError::Cancelled),
            () = self.closed.cancelled() => Err(AgentError::Cancelled),
            () = round_cancelled => Err(AgentError::Cancelled),
            guard = self.question.clone().lock_owned() => {
                if stop.is_cancelled() || self.is_closed() {
                    return Err(AgentError::Cancelled);
                }
                Ok(guard)
            }
        }
    }

    /// A concurrent call may already be asking for this permission.
    /// Recheck after its answer. A call needing no permission never
    /// queues behind a question.
    async fn review_needed(
        &mut self,
        dispatcher: Option<&ToolDispatcher>,
        stop: &tokio_util::sync::CancellationToken,
        covered: impl Fn(&Self) -> bool,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, AgentError> {
        if stop.is_cancelled() || self.is_closed() {
            return Err(AgentError::Cancelled);
        }
        if covered(self) {
            return Ok(None);
        }
        let guard = self.wait_to_ask(stop).await?;
        self.follow_what_was_taken_back(dispatcher).await;
        if stop.is_cancelled() || self.is_closed() {
            return Err(AgentError::Cancelled);
        }
        Ok((!covered(self)).then_some(guard))
    }

    fn bypass_permissions(&mut self) {
        self.bypasses_permissions = true;
    }

    /// The scope a turn of a session under `choice` starts with. Skipping
    /// permissions relaxes asking as unrestricted does, but never in a
    /// session that asks before changes. That the calls it asks about are
    /// asked about every time is the dispatcher's to say
    /// (`ToolDispatcher::asks_each_time`).
    fn for_choice(
        allowed: Vec<QuestionSubject>,
        choice: swage_protocol::client::permission::PermissionChoice,
        skip_permissions: bool,
        attended: bool,
    ) -> Self {
        use swage_protocol::client::permission::PermissionPreset;
        let mut scope = Self::starting_with(allowed);
        match choice.preset {
            PermissionPreset::Unrestricted => scope.bypass_permissions(),
            PermissionPreset::Workspace if skip_permissions && !choice.ask_before_changes => {
                scope.bypass_permissions();
            }
            // A file tool asks about each place outside the run's own.
            PermissionPreset::Workspace
            | PermissionPreset::TakesWhatItNeeds
            | PermissionPreset::UnrestrictedButAsks => {}
        }
        scope.asks_before_changes = choice.ask_before_changes;
        if !attended && !scope.bypasses_permissions {
            scope.mark_unattended();
        }
        scope
    }

    /// Whether `asked` is reached only because the session asks nothing,
    /// with no answer covering it: such reach is recorded.
    fn reached_unanswered(&self, asked: &QuestionSubject) -> bool {
        self.bypasses_permissions
            && !self
                .remembered()
                .iter()
                .any(|allowed| allowed.covers(asked))
    }

    fn mark_unattended(&mut self) {
        self.unattended = true;
    }

    /// Keep an answer the person gave with a remembered scope, for the
    /// gates still to come in this turn.
    fn remember(&mut self, subject: QuestionSubject) {
        let mut allowed = self.remembered();
        if !allowed.contains(&subject) {
            allowed.push(subject);
        }
    }

    /// Drop the answers the person has taken back since they were kept here.
    async fn follow_what_was_taken_back(&mut self, dispatcher: Option<&ToolDispatcher>) {
        let checked = self.remembered().clone();
        if checked.is_empty() {
            return;
        }
        if let Some(dispatcher) = dispatcher
            && let Some(in_force) = dispatcher.answers_in_force().await
        {
            self.remembered().retain(|kept| {
                !checked.contains(kept) || in_force.iter().any(|allowed| allowed.covers(kept))
            });
        }
    }

    /// Whether what `asked` asks about is already allowed: the gateway
    /// bypasses permissions, or an answer the person gave covers it.
    fn allows(&self, asked: &QuestionSubject) -> bool {
        self.bypasses_permissions
            || self
                .remembered()
                .iter()
                .any(|allowed| allowed.covers(asked))
    }

    /// The root through which an answer already given opens the location
    /// `asked` names, with the access it asks for: the location itself
    /// where the gateway bypasses permissions. An answer for a place outside
    /// `within_private`, the private place holding the location, does not
    /// open it (`FilesystemAuthority`). The call's tool still checks each
    /// attachment's write limit itself, so none is consulted here.
    fn location_root(
        &self,
        asked: &QuestionSubject,
        within_private: Option<&str>,
    ) -> Option<std::path::PathBuf> {
        let QuestionSubject::Location { path, access } = asked else {
            return None;
        };
        if self.bypasses_permissions {
            return Some(std::path::PathBuf::from(path));
        }
        let remembered: Vec<(std::path::PathBuf, LocationAccess)> = self
            .remembered()
            .iter()
            .filter_map(|allowed| match allowed {
                QuestionSubject::Location { path, access } => {
                    Some((std::path::PathBuf::from(path), *access))
                }
                _ => None,
            })
            .collect();
        let masked_paths: Vec<std::path::PathBuf> = within_private
            .map(std::path::PathBuf::from)
            .into_iter()
            .collect();
        let authority = swage_tool::filesystem_authority::FilesystemAuthority {
            writable_roots: &[],
            attachments: &[],
            remembered: &remembered,
            masked_paths: &masked_paths,
        };
        match authority.resolve(std::path::Path::new(path), *access) {
            swage_tool::filesystem_authority::LocationDecision::Granted(root) => {
                Some(root.to_path_buf())
            }
            _ => None,
        }
    }

    /// A hook's request that a call be reviewed is passed without a prompt
    /// where the call is already allowed. The review the dispatcher itself
    /// pauses a call for is passed only there too.
    fn passes_hook_review(&self, asked: &QuestionSubject) -> bool {
        self.allows(asked)
    }

    /// Whether a tool's question about `asked` is put to the person of an
    /// `attended` turn. A step only the person can take
    /// is no permission: they are asked to take it whatever the session may
    /// do by itself.
    pub(crate) fn asks_for_a_tool(&self, asked: &QuestionSubject, attended: bool) -> bool {
        self.asks_before_changes
            || !self.bypasses_permissions
            || attended && matches!(asked, QuestionSubject::SignIn { .. })
    }

    /// A request beyond the session's grants in an unattended turn has no
    /// person at hand: a judge that is switched on decides it alone.
    fn routes_reach_to_judge(&self) -> bool {
        self.unattended && !self.bypasses_permissions
    }
}

/// A single-agent runtime that processes messages through an LLM.
pub struct Agent {
    /// Shared, so that what an agent's configuration comes to hold never
    /// changes the size of the agent or of the futures that carry it.
    pub(crate) config: Arc<AgentConfig>,
    pub(crate) provider: Arc<dyn LlmProvider>,
    pub(crate) storage: Arc<dyn Storage>,
    pub(crate) tool_dispatcher: Option<ToolDispatcher>,
    pub(crate) hook_registry: Option<Arc<HookRegistry>>,
    pub(crate) leak_detector: Option<Arc<LeakDetector>>,

    /// Callback to register a oneshot channel for HITL approval decisions.
    /// When set, the agent can pause tool execution and wait for human review.
    pub(crate) approval_registrar: Option<ApprovalChannelRegistrar>,

    /// Who answers for a request beyond the session's grants (crate::judge):
    /// alone when no person is watching, and first when one is, the person
    /// taking the cases it is not sure of. Without one, an unattended turn's
    /// out-of-grant request fails closed.
    pub(crate) request_judge: Option<crate::judge::SharedRequestJudge>,

    pub(crate) request_inputs: Vec<Arc<dyn crate::request_input::RequestInputs>>,

    /// The steps around each model call of the turn (crate::model_call):
    /// those before it settle the messages a round sends, those after it
    /// the round's reply. While any is served after the call, a round's
    /// text is held until they have run.
    pub(crate) model_call_steps: Option<Arc<dyn crate::model_call::ModelCallSteps>>,
    pub(crate) required_step_failure: Option<Arc<std::sync::OnceLock<String>>>,
    /// Why the embedder is stopping every turn at once, set before it wakes
    /// their cancellation tokens: a turn the stop cuts off ends interrupted
    /// with this reason rather than cancelled as by a person's Stop.
    pub(crate) interruption: Option<Arc<std::sync::OnceLock<String>>>,
    /// The turn that asked for a gateway restart, set by the embedder before
    /// stopping turns: that turn ends completed rather than interrupted.
    pub(crate) restart_completing_turn: Option<Arc<std::sync::OnceLock<Uuid>>>,

    /// Handler for tool-as-delegation — called when the LLM invokes the
    /// "delegate" tool. When `None`, delegation tool calls return an error.
    pub(crate) delegation_handler: Option<Arc<dyn crate::delegation::DelegationHandler>>,

    /// Context transfer policy applied when this agent delegates work.
    pub(crate) context_transfer_config: swage_config::ContextTransferConfig,

    /// What writes the summary when this turn's context is compacted, when
    /// the embedder serves summaries through its own step; otherwise the
    /// turn's provider writes it.
    pub(crate) compaction_summariser: Option<Arc<dyn crate::compaction::CompactionSummariser>>,
    /// What the conversation has told the model of its instructions since
    /// they were first sent, for a context that is compacted.
    pub(crate) standing_changes: Option<Arc<dyn crate::compaction::StandingChanges>>,
    /// How a failed turn's explanation is worded where the embedder shows
    /// the person its own wording; otherwise the agent's own is recorded.
    pub(crate) failure_explanation: Option<Arc<dyn crate::failure_explanation::FailureExplanation>>,
}

// ---------------------------------------------------------------------------
// Session management
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Message processing — the core execution loop
// ---------------------------------------------------------------------------

/// An adapter can replace the opening snapshot with the request it actually
/// sent. A model named later in the response need not be the requested one.
fn requested_model(request: &serde_json::Value) -> Option<&str> {
    request["body"]["model"]
        .as_str()
        .or_else(|| request["model_id"].as_str())
        .filter(|model| !model.is_empty())
}

/// The record a Stop leaves of `attempt`: a settlement the provider already
/// queued where one waits, otherwise ended now — as not sent where the
/// adapter said its request was held (`departure`, or a
/// `ProviderRequestHeld` waiting) and it had not left, and as interrupted
/// otherwise.
fn settle_attempt_on_stop(
    stream: &mut (impl futures::Stream<Item = swage_core::StreamChunk> + Unpin),
    mut attempt: swage_core::ProviderAttemptRecord,
    mut departure: Option<swage_core::RequestDeparture>,
) -> swage_core::ProviderAttemptRecord {
    use futures::{FutureExt, StreamExt};

    // The provider may already have settled the attempt while Stop was
    // competing with the next stream read. Preserve a settlement already
    // waiting at the receiver, with bounded work so a chatty stream cannot
    // delay cancellation.
    for _ in 0..64 {
        let Some(Some(chunk)) = stream.next().now_or_never() else {
            break;
        };
        if let swage_core::StreamChunk::ProviderRequestHeld(held) = &chunk {
            departure = Some(held.clone());
        }
        if let swage_core::StreamChunk::ProviderAttempt(record) = chunk
            && record.id == attempt.id
        {
            let round = attempt.round;
            attempt = record;
            attempt.round = round;
            if attempt.ended_at_ms.is_some() {
                return attempt;
            }
        }
    }
    attempt.ended_at_ms = Some(
        chrono::Utc::now()
            .timestamp_millis()
            .try_into()
            .unwrap_or_default(),
    );
    // A request still held is given up here, and does not leave after.
    if departure.is_some_and(|departure| !departure.stop()) {
        attempt.outcome = swage_core::ProviderAttemptOutcome::NotSent;
        attempt.error = Some("the turn was stopped before its request was sent".to_owned());
    } else {
        attempt.outcome = swage_core::ProviderAttemptOutcome::Interrupted;
    }
    attempt
}

impl Agent {
    /// Process a turn through the streaming execution path.
    ///
    /// This method:
    /// - Takes pre-assembled context rather than building it from thread history
    /// - Uses `provider.stream()` for real-time token emission
    /// - Emits [`AgentEvent`]s over `event_tx` for gateway/client forwarding
    /// - Supports cooperative cancellation via `request.cancellation_token`
    ///
    /// Turn state transitions: Pending → Processing → Completed (or Interrupted on
    /// cancellation, Refused on provider refusal, Incomplete on an output limit,
    /// Failed on error).
    pub async fn process_turn_streaming(
        &self,
        request: TurnRequest,
        event_tx: tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<OutboundMessage, AgentError> {
        // Every completion the turn makes on this task is attributed to its
        // session and turn in the gateway's record of completions, as a
        // round of the turn: whatever else the turn asks a model for on the
        // way names its own purpose around its call.
        let attribution = swage_provider::attribution::CompletionAttribution {
            session_id: request.execution.session_id,
            turn_id: request.existing_turn_id,
        };
        let withdrawal = request
            .provider_withdrawal
            .clone()
            .unwrap_or_else(|| request.cancellation_token.clone());
        Box::pin(swage_provider::attribution::COMPLETION_ATTRIBUTION.scope(
            attribution,
            swage_provider::attribution::made_for(
                swage_provider::attribution::MadeFor::purpose(
                    swage_provider::attribution::ModelCallPurpose::Reply,
                ),
                swage_provider::withdrawal::within(
                    withdrawal,
                    self.run_turn_streaming(request, event_tx),
                ),
            ),
        ))
        .await
    }

    async fn run_turn_streaming(
        &self,
        mut request: TurnRequest,
        event_tx: tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<OutboundMessage, AgentError> {
        let execution = request.execution;
        let thread_id = execution.thread_id;
        let user_message = request.user_message;
        let parent_turn_id = request.parent_turn_id;
        let existing_turn_id = request.existing_turn_id;
        let cancel_token = request.cancellation_token;
        let provider_withdrawal = request
            .provider_withdrawal
            .unwrap_or_else(|| cancel_token.clone());
        let compaction_focus = request.compaction_focus;

        // 1. Create a Pending turn (or reuse a pre-created placeholder) before
        // any work begins so the lifecycle is recorded durably.
        let turn = if let Some(existing_turn_id) = existing_turn_id {
            let turn = self
                .storage
                .get_turn(existing_turn_id)
                .await?
                .ok_or_else(|| {
                    AgentError::InvalidConfig(format!(
                        "existing turn {existing_turn_id} was not found"
                    ))
                })?;

            if turn.thread_id != thread_id {
                return Err(AgentError::InvalidConfig(format!(
                    "existing turn {} belongs to thread {}, expected {}",
                    turn.id, turn.thread_id, thread_id
                )));
            }
            if turn.agent_id != self.config.agent_id {
                return Err(AgentError::InvalidConfig(format!(
                    "existing turn {} belongs to agent {}, expected {}",
                    turn.id, turn.agent_id, self.config.agent_id
                )));
            }
            if turn.state != TurnState::Pending {
                return Err(AgentError::InvalidConfig(format!(
                    "existing turn {} must be pending, found {}",
                    turn.id, turn.state
                )));
            }

            turn
        } else {
            self.storage
                .create_turn(NewTurn {
                    thread_id,
                    agent_id: self.config.agent_id.clone(),
                    state: TurnState::Pending,
                    user_input: Some(user_message.clone()),
                    parent_turn_id,
                })
                .await?
        };

        // 2. Emit TurnStarted — gateway can show "processing…" to the client.
        let _ = event_tx.send(AgentEvent::TurnStarted { turn_id: turn.id });

        let execution = TurnExecutionContext {
            turn_id: turn.id,
            ..execution
        };

        // 3. Transition turn → Processing, thread → Processing.
        self.storage
            .update_turn_state(turn.id, TurnState::Processing)
            .await?;
        self.storage
            .update_state(thread_id, ThreadState::Processing)
            .await?;

        let mut calls = round_calls::TurnCalls {
            approval: self.starting_approval_scope(),
            failures: tool_call::IdenticalFailures::default(),
            position: 0,
        };

        // The images the first request will carry are loaded before the
        // context is measured, so their size counts towards its budget; a
        // model that reads none is measured with the notes it is sent.
        self.carry_recent_result_images(&mut request.assembled_context);
        if !self.config.reads_images {
            request.assembled_context = std::mem::take(&mut request.assembled_context)
                .into_iter()
                .map(ChatMessage::without_images)
                .collect();
        }
        let mut reply_events = ReplyEvents {
            sender: &event_tx,
            shown_since_record: String::new(),
        };

        let assembled_context = request.assembled_context;
        let mut conversation = crate::compaction::Conversation::new(compaction_focus);

        // 4. Build initial CompletionRequest from the assembled context.
        let output_requirements = self
            .config
            .output_schema
            .as_ref()
            .map(crate::schema_contract::output_requirements);
        // Earlier turns' reasoning goes back only to a model set to have it
        // sent on every request; this turn's own is added round by round.
        let mut assembled_context: Vec<ChatMessage> =
            if self.config.reasoning_replay == ReasoningReplay::EveryRequest {
                assembled_context
            } else {
                assembled_context
                    .into_iter()
                    .map(|message| message.with_reasoning(Vec::new()))
                    .collect()
            };
        if let Some(requirements) = &output_requirements {
            assembled_context.push(ChatMessage::new(Role::System, requirements));
        }
        let mut llm_request = CompletionRequest {
            messages: assembled_context,
            model: self.config.model_id.clone(),
            effort: request.effort.clone(),
            max_tokens: self.config.max_tokens,
            temperature: self.config.temperature,
            stop_sequences: self.config.stop_sequences.clone(),
            metadata: self.config.generation_metadata.clone(),
            tool_definitions: self
                .tool_dispatcher
                .as_ref()
                .map(ToolDispatcher::tool_definitions)
                .unwrap_or_default(),
        };

        // 5–6. Streaming LLM loop with tool dispatch.
        let mut accumulated = String::new();
        let mut totals = TurnUsage::default();
        // Of the input, what the provider's prompt cache served and wrote,
        // which the turn's cost prices at the cache's rates.
        let mut cached_input = swage_protocol::client::runtime_settings::CachedInput::default();
        let mut total_tool_calls: u32 = 0;
        let mut round = 0usize;
        let mut incomplete_reason;
        let mut provider_explanation;
        // The closing-account request is made at most once per turn.
        let mut closing_account_requested = false;
        let mut closing_notice = None;

        'outer: loop {
            // Check cancellation eagerly before starting each round. This
            // catches pre-cancelled tokens reliably — tokio::select! inside
            // the stream loop is non-deterministic when both branches are
            // immediately ready.
            if cancel_token.is_cancelled() {
                return Err(self
                    .settle_stopped_turn(thread_id, turn.id, &accumulated, &mut reply_events)
                    .await);
            }

            round += 1;

            let round_outcome = self
                .consume_provider_stream(
                    &mut llm_request,
                    &execution,
                    &mut reply_events,
                    &cancel_token,
                    &provider_withdrawal,
                    &accumulated,
                    &mut totals,
                    &mut cached_input,
                    Some(&mut calls),
                    &mut round,
                    &mut conversation,
                )
                .await?;
            incomplete_reason = round_outcome.incomplete_reason;
            provider_explanation = round_outcome.provider_explanation;
            let round_text = round_outcome.text;
            let round_tool_calls = round_outcome.tool_calls;
            total_tool_calls += round_outcome.results.len() as u32;
            let round_native_reasoning = round_outcome.native_reasoning;
            accumulated.push_str(&round_text);

            // An output limit settles partial work; otherwise no tool calls
            // means a final response — unless that response is empty after
            // tool rounds, which is answered once with the closing request
            // (`closing_account`), so the reply never ends on an interim
            // narration of work that may not have happened.
            if incomplete_reason.is_some() {
                break 'outer;
            }
            if round_tool_calls.is_empty() {
                if crate::closing_account::closing_account_due(
                    &round_text,
                    round,
                    closing_account_requested,
                ) {
                    closing_account_requested = true;
                    // The platform's request, not the person's.
                    llm_request.messages.push(
                        ChatMessage::new(Role::User, self.config.closing_account_request.clone())
                            .with_delivered(true),
                    );
                    continue 'outer;
                }
                if closing_account_requested && round_text.trim().is_empty() {
                    let notice = crate::closing_account::ENDED_WITHOUT_ACCOUNT;
                    let content = if accumulated.trim().is_empty() {
                        notice.to_owned()
                    } else {
                        format!("\n\n{notice}")
                    };
                    accumulated.push_str(&content);
                    closing_notice = Some(content);
                }
                break 'outer;
            }

            let round_id = round_outcome.results.iter().find_map(|call| call.record_id);
            let mut round_result_images = Vec::new();
            let mut tool_results = Vec::with_capacity(round_tool_calls.len());
            for (call, settled) in round_tool_calls.iter().zip(round_outcome.results) {
                // Images belong to the result at the same position in the replay.
                if !settled.images.is_empty() {
                    round_result_images.push((tool_results.len(), settled.images));
                }
                tool_results.push(ToolResult {
                    call_id: call.call_id.clone(),
                    content: settled.content,
                    is_error: settled.is_error,
                });
            }

            // Build tool round messages and extend context for the next LLM call.
            let native_replay = if self.config.reasoning_replay == ReasoningReplay::Off {
                &[]
            } else {
                round_native_reasoning.as_slice()
            };
            let mut tool_messages = build_tool_round_messages_with_reasoning(
                &round_tool_calls,
                &tool_results,
                &round_text,
                native_replay,
            );
            if let Some(id) = round_id {
                tool_messages[0] = tool_messages[0].clone().with_record_id(id);
            }
            if let Some(results) = tool_messages.last_mut() {
                for (position, images) in round_result_images {
                    *results = results.clone().with_images_at_result(position, images);
                }
            }
            let mut updated_messages = llm_request.messages.clone();
            updated_messages.extend(tool_messages);
            llm_request = CompletionRequest {
                messages: updated_messages,
                // A tool the run took in this round is offered from the next.
                tool_definitions: self
                    .tool_dispatcher
                    .as_ref()
                    .map(ToolDispatcher::tool_definitions)
                    .unwrap_or_default(),
                ..llm_request
            };
        }

        // 6b. Output schema validation — retry loop.
        //
        // When an output schema is configured, extract JSON from the accumulated
        // response, validate it, and retry the LLM call if validation fails.
        // Without a schema, this block is skipped.
        let mut prior_attempts = String::new();
        let structured_output = if incomplete_reason.is_some() {
            None
        } else if let Some(ref schema_value) = self.config.output_schema {
            // Compile once — AgentConfig::validate() already proved this succeeds.
            let validator = swage_core::json_schema_validator(schema_value)
                .expect("schema was validated at config time");

            let max_retries = self.config.max_output_retries;
            let mut attempt: u32 = 0;

            loop {
                attempt += 1;

                // Step 1/2: validate every JSON value in source order. A model
                // may reason through provisional values before delivering its
                // result, so the final schema-valid value is authoritative.
                let mut last_valid = None;
                let mut last_errors = None;
                for extracted in extract_json_values(&accumulated) {
                    let errors: Vec<SchemaValidationError> = validator
                        .iter_errors(&extracted)
                        .map(|e| SchemaValidationError {
                            path: self.scan_output(&e.instance_path().to_string()),
                            message: self.scan_schema_reply(&e.to_string()),
                        })
                        .collect();
                    if errors.is_empty() {
                        last_valid = Some(extracted);
                    } else {
                        last_errors = Some(errors);
                    }
                }
                if let Some(extracted) = last_valid {
                    // Step 3: validation passed — carry the final valid value.
                    break Some(extracted);
                }
                let validation_errors = last_errors.unwrap_or_else(|| {
                    // No JSON found — treat as a single validation error.
                    vec![SchemaValidationError {
                        path: String::new(),
                        message: "no JSON found in response".into(),
                    }]
                });

                // Each attempt is validated on its own. A failed turn keeps
                // the text of its attempts, excluding an unsent closing notice.
                let attempt_text = closing_notice
                    .take()
                    .and_then(|notice| accumulated.strip_suffix(&notice))
                    .unwrap_or(&accumulated);
                let safe_attempt = self.scan_schema_reply(attempt_text);
                prior_attempts.push_str(&safe_attempt);

                if attempt > max_retries {
                    let exhausted = AgentError::OutputSchemaFailed {
                        attempts: attempt,
                        final_reply: safe_attempt,
                    };
                    let explanation = crate::failure_explanation::describe_schema_failure(
                        attempt,
                        &validation_errors,
                    );
                    self.record_failed_reply(
                        &execution,
                        &prior_attempts,
                        AgentEvent::OutputSchemaFailed {
                            turn_id: turn.id,
                            attempts: attempt,
                            errors: validation_errors,
                        },
                        &explanation,
                        &mut reply_events,
                    )
                    .await;
                    return Err(exhausted);
                }

                // Step 4: retries remain — emit retry event and loop.
                let _ = event_tx.send(AgentEvent::OutputSchemaRetry {
                    turn_id: turn.id,
                    attempt,
                    max_retries,
                    errors: validation_errors.clone(),
                });

                // Build ephemeral feedback: the assistant's failed response followed by
                // a user message describing the validation errors. Neither is persisted.
                let output_requirements = output_requirements
                    .as_ref()
                    .expect("schema validation retries require output requirements");
                let feedback = crate::schema_contract::output_correction(
                    &validation_errors,
                    output_requirements,
                );

                let assistant_msg = ChatMessage::new(Role::Assistant, &accumulated);
                // The platform's notice, not the person's request.
                let feedback_msg = ChatMessage::new(Role::User, feedback).with_delivered(true);
                let mut updated_messages = llm_request.messages.clone();
                updated_messages.push(assistant_msg);
                updated_messages.push(feedback_msg);
                llm_request = CompletionRequest {
                    messages: updated_messages,
                    ..llm_request.clone()
                };

                round += 1;
                let retry_outcome = self
                    .consume_provider_stream(
                        &mut llm_request,
                        &execution,
                        &mut reply_events,
                        &cancel_token,
                        &provider_withdrawal,
                        &prior_attempts,
                        &mut totals,
                        &mut cached_input,
                        None,
                        &mut round,
                        &mut conversation,
                    )
                    .await?;
                incomplete_reason = retry_outcome.incomplete_reason;
                provider_explanation = retry_outcome.provider_explanation;
                accumulated = retry_outcome.text;
                if incomplete_reason.is_some() {
                    break None;
                }
            }
        } else {
            // No output schema configured — skip validation entirely.
            None
        };

        // 8. AfterResponse hook — may modify or block the final accumulated response.
        let response_content = match self.dispatch_after_response(&accumulated).await {
            Ok(content) => content,
            Err(error) => {
                let attempt_text = closing_notice
                    .as_deref()
                    .and_then(|notice| accumulated.strip_suffix(notice))
                    .unwrap_or(&accumulated);
                prior_attempts.push_str(&self.scan_schema_reply(attempt_text));
                self.record_failed_reply(
                    &execution,
                    &prior_attempts,
                    AgentEvent::Error {
                        message: error.to_string(),
                        provider_failure: false,
                    },
                    &error.to_string(),
                    &mut reply_events,
                )
                .await;
                return Err(error);
            }
        };

        // 9. Leak detection — redact credentials from the assistant response.
        let safe_content = self.scan_reply(&response_content);

        // 10. Persist assistant message.
        self.storage
            .append_message(swage_storage::model::AppendMessage {
                client_id: None,
                thread_id,
                attachments: Vec::new(),
                turn_id: Some(turn.id),
                role: Role::Assistant,
                origin: swage_storage::MessageOrigin::Assistant,
                delivered: false,
                content: safe_content.clone(),
                agent_id: self.config.agent_id.clone(),
            })
            .await?;

        // Persist the cause beside the partial response, including delegated
        // turns whose events never pass through the gateway projection loop.
        let incomplete_account = if let Some(reason) = &incomplete_reason {
            Some(Box::new(
                self.storage
                    .append_message(swage_storage::model::AppendMessage {
                        client_id: None,
                        thread_id,
                        turn_id: Some(turn.id),
                        role: Role::User,
                        origin: swage_storage::MessageOrigin::Platform,
                        delivered: true,
                        content: match provider_explanation.as_deref() {
                            Some(explanation) if reason == "content_filter" => format!(
                                "{STOPPED_EARLY_ACCOUNT_PREFIX} the provider's content filter \
                                 stopped the response ({reason}). The provider said: {explanation}"
                            ),
                            _ => format!(
                                "{STOPPED_EARLY_ACCOUNT_PREFIX} {} ({reason}).",
                                if reason == "content_filter" {
                                    "the provider's content filter stopped the response"
                                } else {
                                    "output token limit reached"
                                }
                            ),
                        },
                        attachments: Vec::new(),
                        agent_id: self.config.agent_id.clone(),
                    })
                    .await?,
            ))
        } else {
            None
        };

        // 11. Store the response, the structured result it was asked for and
        // then the terminal state, so no reader finds the turn completed
        // without them. Usage was stored as each round reported it.
        self.storage.update_response(turn.id, &safe_content).await?;
        // The structured result is the work asked for: a turn that cannot
        // keep it fails, saying so.
        if let Some(structured) = structured_output.as_ref()
            && let Err(error) = self
                .storage
                .update_structured_output(turn.id, structured)
                .await
        {
            let message = format!("structured output could not be persisted: {error}");
            let failed = AgentEvent::Error {
                message: message.clone(),
                provider_failure: false,
            };
            self.fail_turn_and_idle(turn.id, thread_id, &message, &failed)
                .await;
            let _ = event_tx.send(failed);
            return Err(AgentError::StorageFailed(error));
        }
        if let Some(account) = &incomplete_account {
            self.storage
                .end_turn_with_reason(turn.id, TurnState::Incomplete, &account.content)
                .await?;
        } else {
            self.storage
                .update_turn_state(turn.id, TurnState::Completed)
                .await?;
        }

        // 12. Thread → Idle.
        self.storage
            .update_state(thread_id, ThreadState::Idle)
            .await?;

        // The model never wrote the closing notice, so no stream showed it.
        // A hook may have taken it out of the reply again.
        if let Some(notice) = closing_notice.filter(|notice| safe_content.ends_with(notice)) {
            reply_events.show(&notice);
        }

        // 13. Emit TurnCompleted — final event, signals the turn is done.
        let _ = event_tx.send(AgentEvent::TurnCompleted {
            incomplete_reason: incomplete_reason.clone(),
            incomplete_account,
            turn_id: turn.id,
            input_tokens: totals.input_tokens,
            output_tokens: totals.output_tokens,
            cached_input,
            tool_calls_count: total_tool_calls,
            structured_output: structured_output.clone(),
        });

        // 14. Return outbound message.
        Ok(OutboundMessage {
            incomplete_reason,
            response: safe_content,
            turn_id: turn.id,
            input_tokens: totals.input_tokens.unwrap_or_default(),
            output_tokens: totals.output_tokens.unwrap_or_default(),
            tool_calls_count: total_tool_calls,
            structured_output,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn consume_provider_stream(
        &self,
        request: &mut CompletionRequest,
        execution: &TurnExecutionContext,
        reply_events: &mut ReplyEvents<'_>,
        cancel_token: &tokio_util::sync::CancellationToken,
        withdrawal: &tokio_util::sync::CancellationToken,
        accumulated_prefix: &str,
        totals: &mut TurnUsage,
        cached_input: &mut swage_protocol::client::runtime_settings::CachedInput,
        mut turn_calls: Option<&mut round_calls::TurnCalls>,
        round_number: &mut usize,
        conversation: &mut crate::compaction::Conversation,
    ) -> Result<StreamRoundOutcome, AgentError> {
        let mut batches = Vec::new();
        let mut refused = false;
        loop {
            let round = *round_number;
            let prepare = async {
                if !refused {
                    conversation
                        .restore(self, execution.thread_id, &mut request.messages)
                        .await?;
                    for inputs in &self.request_inputs {
                        let arrivals = inputs.pending(execution, round, &request.messages).await?;
                        for arrival in &arrivals {
                            conversation.pin(arrival.message().id());
                        }
                        crate::request_input::append(&mut request.messages, &arrivals);
                        batches.push((inputs, arrivals));
                    }
                    if let Some(steps) = &self.model_call_steps {
                        request.messages = steps
                            .before(round, std::mem::take(&mut request.messages))
                            .await;
                    }
                    self.carry_recent_result_images(&mut request.messages);
                    if let Some(error) = self.required_step_error() {
                        return Err(error);
                    }
                }
                conversation
                    .fit(
                        self,
                        execution,
                        request,
                        round,
                        refused,
                        reply_events.sender,
                    )
                    .await?;
                // Record the actual positions after each cut. A refusal retries
                // exactly this batch, without asking sources or steps again.
                for (inputs, arrivals) in &batches {
                    let offers = crate::request_input::offers(
                        execution,
                        round,
                        &request.messages,
                        arrivals.clone(),
                    );
                    if !offers.is_empty() {
                        inputs.offered(offers).await?;
                    }
                }
                Ok(())
            };
            match crate::compaction::while_active(Some(cancel_token), Box::pin(prepare)).await {
                None => {
                    return Err(self
                        .settle_stopped_turn(
                            execution.thread_id,
                            execution.turn_id,
                            accumulated_prefix,
                            reply_events,
                        )
                        .await);
                }
                Some(Err(error)) => {
                    self.fail_reply(execution, accumulated_prefix, reply_events, &error)
                        .await;
                    return Err(error);
                }
                Some(Ok(())) => {}
            }
            let outcome = self
                .stream_prepared(
                    request,
                    execution,
                    reply_events,
                    cancel_token,
                    withdrawal,
                    accumulated_prefix,
                    totals,
                    cached_input,
                    turn_calls.as_deref_mut(),
                    round,
                )
                .await;
            if !matches!(outcome, Err(AgentError::ContextTooLong)) {
                return outcome;
            }
            if refused {
                self.fail_reply(
                    execution,
                    accumulated_prefix,
                    reply_events,
                    &AgentError::ContextTooLong,
                )
                .await;
                return outcome;
            }
            refused = true;
            *round_number += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_prepared(
        &self,
        request: &CompletionRequest,
        execution: &TurnExecutionContext,
        reply_events: &mut ReplyEvents<'_>,
        cancel_token: &tokio_util::sync::CancellationToken,
        withdrawal: &tokio_util::sync::CancellationToken,
        accumulated_prefix: &str,
        totals: &mut TurnUsage,
        cached_input: &mut swage_protocol::client::runtime_settings::CachedInput,
        turn_calls: Option<&mut round_calls::TurnCalls>,
        round: usize,
    ) -> Result<StreamRoundOutcome, AgentError> {
        use futures::StreamExt;
        let event_tx = reply_events.sender;
        let request_snapshot = self.provider.provider_request_snapshot(request, true);
        let _ = event_tx.send(AgentEvent::ProviderRequestPrepared {
            turn_id: execution.turn_id,
            round,
            at: chrono::Utc::now(),
            request: request_snapshot,
        });

        // A Stop withdraws the round's calls before it cancels the turn, so
        // no request a wrapper is still deciding on leaves after it.
        let mut stream = swage_provider::withdrawal::withdrawn_with(withdrawal, || {
            self.provider.stream(request.clone())
        });
        // Once the round's calls are withdrawn, nothing more is read from
        // them: the turn's cancellation follows, and settles the round.
        let mut withdrawn = false;
        let mut text = String::new();
        // Where steps follow the model call, the round's text waits here
        // for them: none of it is shown, and none is kept, until the reply
        // is whole and they have settled it.
        let steps_after = self
            .model_call_steps
            .as_ref()
            .filter(|steps| steps.serves_after());
        let mut held = steps_after.map(|_| String::new());
        // The reply text the stream says it is holding back, which a Stop
        // keeps as the end of the partial reply.
        let mut held_by_stream = swage_core::ReportedHeldText::default();
        let mut finish_reason = swage_core::FinishReason::Unknown;
        let collect_tool_calls = turn_calls.is_some();
        let (calls, runner) = round_calls::open(
            self,
            execution,
            &request.messages,
            event_tx,
            round,
            turn_calls,
            cancel_token,
            withdrawal,
        );
        let round_body = async {
            // Move `calls` into `round_body` so `cmd_tx` always drops when
            // `round_body` exits on any return or `?`, letting `runner.run()` end.
            let calls = calls;
            let route = self
                .tool_dispatcher
                .as_ref()
                .and_then(|d| d.registry().call_route());
            let mut awaiting_target = std::collections::HashSet::new();
            let mut requested_calls = 0u32;
            let mut settled = false;
            let mut settle = |outcome| {
                if !settled {
                    settled = true;
                    let _ = event_tx.send(AgentEvent::ProviderRoundSettled {
                        turn_id: execution.turn_id,
                        round,
                        at: chrono::Utc::now(),
                        outcome,
                    });
                }
            };
            let mut native_reasoning = Vec::new();
            let mut incomplete_reason = None;
            // The provider's own account of why it stopped, as its response witness reports it.
            let mut provider_stop_reason = None;
            let mut latest_witness: Option<swage_core::ProviderResponseWitness> = None;
            let record_witness = |latest: &mut Option<swage_core::ProviderResponseWitness>| {
                if let Some(witness) = latest.take() {
                    let _ = event_tx.send(AgentEvent::ProviderResponseCaptured {
                        turn_id: execution.turn_id,
                        round,
                        witness,
                    });
                }
            };
            // Plain reasoning deltas arrive token-by-token from streaming providers;
            // coalesce them into one event per round (or attempt) so downstream
            // snapshot persistence does not rewrite the context record per token.
            let mut passages = Vec::<swage_storage::model::ReasoningPassage>::new();
            let mut pending_reasoning = String::new();
            let flush_reasoning = |pending: &mut String| {
                if !pending.is_empty() {
                    let _ = event_tx.send(AgentEvent::ProviderReasoningCaptured {
                        turn_id: execution.turn_id,
                        round,
                        content: std::mem::take(pending),
                        details: None,
                    });
                }
            };
            totals.begin_attempt();
            let mut tokens_dirty = false;
            let mut last_tokens_flush: Option<std::time::Instant> = None;
            let mut active_attempt: Option<swage_core::ProviderAttemptRecord> = None;
            // The attempt settles before the error arrives. Keep the route it
            // actually used, which can differ from the first one requested.
            let mut serving_route = None;
            let failed_request = |route: Option<(Option<String>, String)>,
                                  failure: &AgentError,
                                  cause: &str,
                                  stopped_by_plugin: bool| {
                let (provider_id, model) = route.unwrap_or_else(|| {
                    (
                        None,
                        request
                            .model
                            .clone()
                            .unwrap_or_else(|| self.provider.model_id().to_owned()),
                    )
                });
                let provider_id = provider_id
                    .or_else(|| self.provider.configured_provider_id().map(str::to_owned));
                // A key refusal may have stopped this call locally. In that
                // case the refusal itself identifies the earlier request.
                AgentEvent::ProviderFailure(
                    failure
                        .key_failure(&model, provider_id.as_deref())
                        .unwrap_or_else(|| swage_protocol::client::conversation::ProviderFailure {
                            key_failure: false,
                            stopped_by_plugin,
                            cause: cause.to_owned(),
                            provider_id,
                            model,
                        }),
                )
            };
            // Whether the open attempt's request has left, where its adapter
            // says: `Some(false)` from when it is ready until it leaves.
            let mut attempt_departure: Option<swage_core::RequestDeparture> = None;

            let mut interruption: Option<round_calls::CallFailure> = None;
            loop {
                tokio::select! {
                    biased;
                    () = async {
                        if interruption.is_none() {
                            cancel_token.cancelled().await;
                        }
                    } => {
                        // A stopped turn sends nothing more: dropping the
                        // stream ends its attempt and any retry it would start,
                        // before the stop's settlement is written.
                        let settled_attempt = active_attempt.take()
                            .map(|record| settle_attempt_on_stop(&mut stream, record, attempt_departure.take()));
                        drop(stream);
                        flush_reasoning(&mut pending_reasoning);
                        record_witness(&mut latest_witness);
                        if tokens_dirty {
                            let _ = self
                                .storage
                                .update_reported_tokens(
                                    execution.turn_id,
                                    totals.input_tokens.map(i64::from),
                                    totals.output_tokens.map(i64::from),
                                )
                                .await;
                        }
                        if let Some(record) = settled_attempt {
                            let _ = event_tx.send(AgentEvent::ProviderAttempt { turn_id: execution.turn_id, record });
                        }
                        // Where steps after the model call hold the round's
                        // text, none of it is kept, held text included.
                        let held_text = if held.is_none() { held_by_stream.text() } else { "" };
                        self.persist_terminal_reasoning_best_effort(
                            execution.turn_id,
                            round,
                            &text,
                            reply_events,
                            &mut passages,
                            event_tx,
                        )
                        .await;
                        let stopped = calls.interrupt(
                            self,
                            execution,
                            interruption.unwrap_or((AgentError::Cancelled, Vec::new(), Vec::new())),
                            &format!("{accumulated_prefix}{text}{held_text}"),
                            reply_events,
                        ).await;
                        settle(ProviderRoundOutcome::Interrupted);
                        return Err(stopped);
                    }
                    () = calls.error_occurred() => {
                        interruption = Some((AgentError::Cancelled, Vec::new(), Vec::new()));
                    }
                    () = withdrawal.cancelled(), if !withdrawn => {
                        withdrawn = true;
                    }
                    chunk = stream.next(), if !withdrawn => {
                        // Withdrawal can happen *inside* this poll, after select
                        // checked the token. The resulting error belongs to Stop.
                        if withdrawal.is_cancelled() || cancel_token.is_cancelled() {
                            withdrawn = true;
                            continue;
                        }
                        if let Some(outcome) = calls.provider_outcome(chunk.as_ref(), requested_calls) {
                            let drain = matches!(outcome, ProviderRoundOutcome::Failed { .. })
                                || matches!(chunk, Some(StreamChunk::Done {
                                    finish_reason: Some(swage_core::FinishReason::Refusal)
                                }));
                            settle(outcome);
                            if drain && let Err(error) = calls.finish_round().await {
                                interruption = Some(error);
                                continue;
                            }
                        }
                        if let Some(chunk) = &chunk {
                            held_by_stream.follow(chunk);
                        }
                        match chunk {
                            Some(StreamChunk::Done { finish_reason: Some(swage_core::FinishReason::Refusal) }) => {
                                flush_reasoning(&mut pending_reasoning);
                                record_witness(&mut latest_witness);
                                if tokens_dirty {
                                    self.storage
                                        .update_reported_tokens(
                                            execution.turn_id,
                                            totals.input_tokens.map(i64::from),
                                            totals.output_tokens.map(i64::from),
                                        )
                                        .await?;
                                }
                                self.persist_terminal_reasoning(
                                    execution.turn_id,
                                    round,
                                    &text,
                                    reply_events,
                                    &mut passages,
                                )
                                .await?;
                                self.persist_terminal_response(execution, &format!("{accumulated_prefix}{text}")).await?;
                                let reason = provider_stop_reason.as_deref().map_or_else(
                                    || "The model refused this request.".to_owned(),
                                    |reason| format!("The model refused this request. The provider said: {reason}"),
                                );
                                self.storage
                                    .end_turn_with_reason(execution.turn_id, TurnState::Refused, &reason)
                                    .await?;
                                self.storage.update_state(execution.thread_id, ThreadState::Idle).await?;
                                let _ = event_tx.send(AgentEvent::ProviderRefused { turn_id: execution.turn_id });
                                return Err(AgentError::ProviderRefused);
                            }
                            Some(StreamChunk::ToolCallsClosed) => {}
                            None => break,
                            Some(StreamChunk::Done { finish_reason: reported }) => {
                                incomplete_reason = match reported {
                                    Some(swage_core::FinishReason::Length) => Some("length".to_owned()),
                                    Some(swage_core::FinishReason::ContentFilter) => {
                                        Some("content_filter".to_owned())
                                    }
                                    _ => None,
                                };
                                finish_reason = reported.unwrap_or(finish_reason);
                                break;
                            }
                            Some(StreamChunk::Delta { content }) => match held.as_mut() {
                                Some(held) => held.push_str(&content),
                                None => {
                                    text.push_str(&content);
                                    reply_events.show(&content);
                                }
                            },
                            // Held text is never shown: it may yet turn out
                            // not to be the reply's. `held_by_stream` keeps it
                            // for a Stop.
                            Some(StreamChunk::HeldReplyText { .. }) => {}
                            Some(StreamChunk::Reasoning { content, details }) => {
                                if !content.is_empty() {
                                    let after_bytes = reply_events.shown_since_record.len();
                                    if let Some(last) = passages.last_mut()
                                        && last.after_bytes == after_bytes
                                    {
                                        last.text.push_str(&content);
                                    } else {
                                        passages.push(swage_storage::model::ReasoningPassage {
                                            after_bytes,
                                            text: content.clone(),
                                        });
                                    }
                                    let _ = event_tx.send(AgentEvent::Reasoning { content: content.clone() });
                                }
                                if details.is_none() {
                                    pending_reasoning.push_str(&content);
                                } else {
                                    flush_reasoning(&mut pending_reasoning);
                                    let _ = event_tx.send(AgentEvent::ProviderReasoningCaptured {
                                        turn_id: execution.turn_id,
                                        round,
                                        content,
                                        details,
                                    });
                                }
                            }
                            Some(StreamChunk::NativeReasoning(kept)) => native_reasoning.push(kept),
                            Some(StreamChunk::Usage(usage)) => {
                                totals.add(&usage);
                                cached_input.add(
                                    swage_protocol::client::runtime_settings::CachedInput::of(&usage),
                                );
                                // Persist the first report immediately and coalesce
                                // rapid per-chunk updates from streaming-usage
                                // providers (flushing any remainder on round exit).
                                if last_tokens_flush
                                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(500))
                                {
                                    if let Err(error) = self.storage
                                        .update_reported_tokens(
                                            execution.turn_id,
                                            totals.input_tokens.map(i64::from),
                                            totals.output_tokens.map(i64::from),
                                        )
                                        .await
                                    {
                                        interruption = Some((error.into(), Vec::new(), Vec::new()));
                                        continue;
                                    }
                                    last_tokens_flush = Some(std::time::Instant::now());
                                    tokens_dirty = false;
                                } else {
                                    tokens_dirty = true;
                                }
                            }
                            Some(StreamChunk::Upstream(_)) => {}
                            Some(StreamChunk::ProviderResponseWitness(witness)) => {
                                provider_stop_reason = witness.stop_reason.clone();
                                latest_witness = Some(witness);
                            }
                            Some(StreamChunk::ProviderAttempt(mut record)) => {
                                record.round = round;
                                let model = record.request.as_ref()
                                    .and_then(requested_model)
                                    .unwrap_or(&record.model_id);
                                serving_route = Some((record.provider_id.clone(), model.to_owned()));
                                active_attempt = if record.ended_at_ms.is_none() {
                                    if active_attempt.as_ref().is_none_or(|previous| previous.id != record.id) {
                                        totals.begin_attempt();
                                        flush_reasoning(&mut pending_reasoning);
                                        record_witness(&mut latest_witness);
                                        provider_stop_reason = None;
                                        attempt_departure = None;
                                    }
                                    Some(record.clone())
                                } else {
                                    None
                                };
                                let _ = event_tx.send(AgentEvent::ProviderAttempt { turn_id: execution.turn_id, record });
                            }
                            // A retry layer folds this into its attempt; reached
                            // here, it belongs to the attempt still open.
                            Some(StreamChunk::ProviderRequestSent { request, .. }) => {
                                if let Some(model) = requested_model(&request) {
                                    let provider = active_attempt.as_ref()
                                        .and_then(|attempt| attempt.provider_id.clone());
                                    serving_route = Some((provider, model.to_owned()));
                                }
                                if let Some(record) = active_attempt.as_mut() {
                                    record.request = Some(request);
                                    let _ = event_tx.send(AgentEvent::ProviderAttempt { turn_id: execution.turn_id, record: record.clone() });
                                }
                            }
                            // The retry layer settles its attempt by this; the
                            // attempt records reaching here are already settled.
                            Some(StreamChunk::ProviderRequestNotSent) => {}
                            Some(StreamChunk::ProviderRequestRefused { resending, .. }) => {
                                if resending.is_some() {
                                    attempt_departure = resending;
                                }
                            }
                            Some(StreamChunk::ProviderRequestHeld(departure)) => attempt_departure = Some(departure),
                            Some(StreamChunk::ProviderRetryStarted { attempt, max_retries, provider, wait_ms }) => {
                                let _ = event_tx.send(AgentEvent::ProviderRetryStarted {
                                    turn_id: execution.turn_id,
                                    attempt,
                                    max_retries,
                                    provider,
                                    wait_ms,
                                });
                            }
                            Some(StreamChunk::ProviderRetrySettled { attempt, max_retries, provider, success }) => {
                                let _ = event_tx.send(AgentEvent::ProviderRetrySettled {
                                    turn_id: execution.turn_id,
                                    attempt,
                                    max_retries,
                                    provider,
                                    success,
                                });
                            }
                            Some(chunk @ (
                                StreamChunk::Error { .. }
                                | StreamChunk::ProviderFailure(_)
                                | StreamChunk::ProviderClientUnavailable { .. }
                                | StreamChunk::ProviderRedirected { .. }
                                | StreamChunk::ProviderCallStopped { .. }
                            )) => {
                                use swage_core::ProviderError;
                                let stopped_by_plugin = matches!(
                                    &chunk,
                                    StreamChunk::ProviderCallStopped { .. }
                                        | StreamChunk::ProviderFailure(ProviderError::CallStopped { .. })
                                );
                                let (error, message) = match chunk {
                                    StreamChunk::ProviderFailure(error) => {
                                        let message = error.to_string();
                                        (error, message)
                                    }
                                    StreamChunk::ProviderCallStopped { message, .. }
                                    | StreamChunk::Error { message }
                                    | StreamChunk::ProviderClientUnavailable { message }
                                    | StreamChunk::ProviderRedirected { message } =>
                                        (ProviderError::StreamError(message.clone()), message),
                                    _ => unreachable!(),
                                };
                                flush_reasoning(&mut pending_reasoning);
                                record_witness(&mut latest_witness);
                                if tokens_dirty {
                                    let _ = self
                                        .storage
                                        .update_reported_tokens(
                                            execution.turn_id,
                                            totals.input_tokens.map(i64::from),
                                            totals.output_tokens.map(i64::from),
                                        )
                                        .await;
                                }
                                if requested_calls == 0 && text.is_empty()
                                    && held.as_ref().is_none_or(String::is_empty)
                                    && !stopped_by_plugin && !error.is_key_failure()
                                    && swage_provider::is_context_length_refusal(&message)
                                {
                                    return Err(AgentError::ContextTooLong);
                                }
                                let persisted_reasoning = self
                                    .persist_terminal_reasoning(
                                        execution.turn_id,
                                        round,
                                        &text,
                                        reply_events,
                                        &mut passages,
                                    )
                                    .await;
                                let persisted = self.persist_terminal_response(
                                    execution,
                                    &format!("{accumulated_prefix}{text}"),
                                ).await;
                                let failure = AgentError::ProviderFailed(error);
                                let failed = failed_request(serving_route, &failure, &message, stopped_by_plugin);
                                self.fail_turn_and_idle(execution.turn_id, execution.thread_id, &failure.to_string(), &failed).await;
                                let _ = event_tx.send(failed);
                                if let Err(error) = persisted_reasoning {
                                    let _ = event_tx.send(AgentEvent::RecordIntegrityLost {
                                        turn_id: execution.turn_id,
                                        reason: format!("streamed reasoning could not be persisted: {error}"),
                                    });
                                }
                                if let Err(error) = persisted {
                                    let _ = event_tx.send(AgentEvent::RecordIntegrityLost {
                                        turn_id: execution.turn_id,
                                        reason: format!("partial response could not be persisted: {error}"),
                                    });
                                }
                                return Err(failure);
                            }
                            Some(StreamChunk::ProviderAnomaly { message }) => {
                                flush_reasoning(&mut pending_reasoning);
                                record_witness(&mut latest_witness);
                                if tokens_dirty {
                                    self.storage
                                        .update_reported_tokens(
                                            execution.turn_id,
                                            totals.input_tokens.map(i64::from),
                                            totals.output_tokens.map(i64::from),
                                        )
                                        .await?;
                                }
                                self.persist_terminal_reasoning(
                                    execution.turn_id,
                                    round,
                                    &text,
                                    reply_events,
                                    &mut passages,
                                )
                                .await?;
                                self.persist_terminal_response(execution, &format!("{accumulated_prefix}{text}")).await?;
                                let failure = AgentError::ProviderFailed(
                                    swage_core::ProviderError::ProviderAnomaly(message.clone()),
                                );
                                let failed = failed_request(serving_route, &failure, &message, false);
                                self.fail_turn_and_idle(execution.turn_id, execution.thread_id, &failure.to_string(), &failed).await;
                                let _ = event_tx.send(failed);
                                return Err(failure);
                            }
                            Some(StreamChunk::ToolPreparing { index, name, arguments }) => {
                                if let Some(name) = &name && steps_after.is_none() {
                                    calls.named(index.into(), name);
                                }
                                // Argument fragments have no name. Wait for the
                                // target of an indirect call before showing it.
                                if let (Some(route), Some(name)) = (route, &name) {
                                    if name == &route.name {
                                        awaiting_target.insert(index);
                                    } else {
                                        awaiting_target.remove(&index);
                                    }
                                }
                                if collect_tool_calls && !awaiting_target.contains(&index) {
                                    let _ = event_tx.send(AgentEvent::ToolPreparing { index, name, arguments });
                                }
                            }
                            Some(StreamChunk::ToolUse { call_id, name, arguments }) => {
                                requested_calls = requested_calls.saturating_add(1);
                                calls.receive(None, Vec::new(), ToolCall { call_id, name, arguments }, steps_after.is_some()).await;
                            }
                            Some(StreamChunk::ToolUseAt { index, earlier, call }) => {
                                requested_calls = requested_calls.saturating_add(1);
                                calls.receive(Some(index), earlier, call, steps_after.is_some()).await;
                            }
                        }
                    }
                }
            }

            flush_reasoning(&mut pending_reasoning);
            record_witness(&mut latest_witness);
            if tokens_dirty
                && let Err(error) = self
                    .storage
                    .update_reported_tokens(
                        execution.turn_id,
                        totals.input_tokens.map(i64::from),
                        totals.output_tokens.map(i64::from),
                    )
                    .await
            {
                return Err(calls
                    .interrupt(
                        self,
                        execution,
                        (error.into(), Vec::new(), Vec::new()),
                        &format!("{accumulated_prefix}{text}"),
                        reply_events,
                    )
                    .await);
            }
            // The round is settled as the provider answered it. The steps after
            // the model call now settle the reply the turn goes on with, and the
            // person is shown the text they return.
            let direct = if let (Some(steps), Some(held)) = (steps_after, held) {
                let mut held_calls = calls.take_for_steps().await;
                let permitted = if collect_tool_calls && incomplete_reason.is_none() {
                    ReplyCalls::Open
                } else {
                    held_calls.clear();
                    ReplyCalls::Closed
                };
                let reply = ModelReply {
                    text: held,
                    tool_calls: held_calls,
                    finish_reason,
                };
                let reply = tokio::select! {
                    biased;
                    () = cancel_token.cancelled() => {
                        self.persist_terminal_reasoning_best_effort(
                            execution.turn_id,
                            round,
                            &text,
                            reply_events,
                            &mut passages,
                            event_tx,
                        )
                        .await;
                        return Err(self
                            .settle_stopped_turn(
                                execution.thread_id,
                                execution.turn_id,
                                accumulated_prefix,
                                reply_events,
                            )
                            .await);
                    }
                    reply = steps.after(round, reply, permitted) => reply,
                };
                if self.required_step_error().is_some() {
                    self.persist_terminal_reasoning_best_effort(
                        execution.turn_id,
                        round,
                        &text,
                        reply_events,
                        &mut passages,
                        event_tx,
                    )
                    .await;
                }
                self.check_required_step(execution, accumulated_prefix, reply_events)
                    .await?;
                text = reply.text;
                reply_events.show(&text);
                Some(reply.tool_calls)
            } else {
                None
            };
            // Keep the completed reply before waiting for calls to settle.
            // On a failed write we still own the calls and their records.
            let has_calls = direct
                .as_ref()
                .map_or(requested_calls != 0, |calls| !calls.is_empty());
            if (!passages.is_empty() || !native_reasoning.is_empty() || has_calls)
                && let Err(error) = self
                    .record_round_reply(
                        execution.turn_id,
                        round,
                        &text,
                        reply_events,
                        std::mem::take(&mut passages),
                        native_reasoning.clone(),
                    )
                    .await
            {
                return Err(calls
                    .interrupt(
                        self,
                        execution,
                        (error.into(), Vec::new(), Vec::new()),
                        &format!("{accumulated_prefix}{text}"),
                        reply_events,
                    )
                    .await);
            }
            if let Some(direct) = direct {
                calls.start_direct(direct);
            }
            // `runner.stop` is a child of `cancel_token`, so a Stop cancels every
            // running call directly and `finish_round` returns its failure with
            // all collected `ending_calls` settlements intact.
            let (tool_calls, results) = match calls.finish_round().await {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.persist_terminal_reasoning_best_effort(
                        execution.turn_id,
                        round,
                        &text,
                        reply_events,
                        &mut passages,
                        event_tx,
                    )
                    .await;
                    let err = calls
                        .interrupt(
                            self,
                            execution,
                            error,
                            &format!("{accumulated_prefix}{text}"),
                            reply_events,
                        )
                        .await;
                    return Err(err);
                }
            };

            if withdrawal.is_cancelled() || cancel_token.is_cancelled() {
                cancel_token.cancelled().await;
                return Err(self
                    .settle_stopped_turn(
                        execution.thread_id,
                        execution.turn_id,
                        &format!("{accumulated_prefix}{text}"),
                        reply_events,
                    )
                    .await);
            }
            let provider_explanation = provider_stop_reason
                .filter(|_| incomplete_reason.as_deref() == Some("content_filter"));
            Ok(StreamRoundOutcome {
                incomplete_reason,
                provider_explanation,
                text,
                tool_calls,
                results,
                native_reasoning,
            })
        };
        let ((), outcome) = tokio::join!(runner.run(), round_body);
        outcome
    }
}

/// The reply as the person watching the turn is shown it: every piece as the
/// model writes it, before any hook, output schema or masking has settled the
/// reply. What the record keeps is masked where it is written
/// ([`Agent::record_round_reply`], [`Agent::scan_output`]), and a view puts
/// the recorded reply in place of what it was shown once the turn ends.
struct ReplyEvents<'a> {
    sender: &'a tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    /// The text shown since the last recorded provider round, so the record
    /// places each passage on the side of each tool call that it was drawn on.
    shown_since_record: String,
}

impl ReplyEvents<'_> {
    fn show(&mut self, text: &str) {
        if !text.is_empty() {
            self.shown_since_record.push_str(text);
            let _ = self.sender.send(AgentEvent::Token {
                content: text.to_owned(),
            });
        }
    }
}

/// Where the place `at` in `shown` falls once `mask` has made `masked` of it.
/// A place inside something masked falls just before what stands for it. A
/// JSON document is written afresh when a value in it is masked, with spacing
/// and an order of keys that need not be its own, so a place inside one can
/// fall before the document.
fn place_once_masked(shown: &str, masked: &str, at: usize, mask: &dyn Fn(&str) -> String) -> usize {
    if shown == masked {
        return at;
    }
    let before = mask(&shown[..at]);
    if masked.starts_with(&before) {
        return before.len();
    }
    let after = mask(&shown[at..]);
    if let Some(before) = masked.strip_suffix(&after)
        && !after.is_empty()
    {
        return before.len();
    }
    let document = swage_core::secret_masking::unfinished_document(&shown[..at]);
    if document < at {
        return place_once_masked(shown, masked, document, mask);
    }
    before
        .char_indices()
        .zip(masked.chars())
        .find(|((_, before), after)| before != after)
        .map_or(before.len().min(masked.len()), |((index, _), _)| index)
}

#[cfg(test)]
mod reply_event_tests {
    #[test]
    fn stop_keeps_an_attempts_already_buffered_settlement() {
        use swage_core::{ProviderAttemptOutcome, ProviderAttemptRecord, StreamChunk};
        let active = ProviderAttemptRecord {
            id: "attempt".into(),
            round: 2,
            attempt: 1,
            provider: "mock".into(),
            provider_id: Some("test-provider".into()),
            model_id: "mock".into(),
            contributed_output: false,
            route_id: "direct".into(),
            destination: None,
            request: None,
            started_at_ms: 1,
            ended_at_ms: None,
            outcome: ProviderAttemptOutcome::Outstanding,
            usage: None,
            error: None,
        };
        let mut pending = futures::stream::pending();
        assert_eq!(
            super::settle_attempt_on_stop(&mut pending, active.clone(), None).outcome,
            ProviderAttemptOutcome::Interrupted
        );

        for outcome in [
            ProviderAttemptOutcome::Succeeded,
            ProviderAttemptOutcome::Failed,
        ] {
            let settled = ProviderAttemptRecord {
                outcome,
                round: 0,
                ended_at_ms: Some(2),
                contributed_output: true,
                ..active.clone()
            };
            let mut ready = futures::stream::iter([StreamChunk::ProviderAttempt(settled)]);
            let recorded = super::settle_attempt_on_stop(&mut ready, active.clone(), None);
            assert_eq!(recorded.outcome, outcome);
            assert_eq!(recorded.ended_at_ms, Some(2));
            assert_eq!(recorded.round, active.round);
            assert_eq!(recorded.provider_id, active.provider_id);
            assert!(recorded.contributed_output);
        }
    }

    use super::*;

    #[test]
    fn a_place_in_the_shown_text_is_kept_through_masking() {
        let mask = |text: &str| text.replace("hidden-value", "[REDACTED_SECRET]");
        let shown = "Clé hidden-value, then more";
        let masked = mask(shown);
        let place = |before: &str| place_once_masked(shown, &masked, before.len(), &mask);
        assert_eq!(place(""), 0);
        assert_eq!(place("Clé "), "Clé ".len());
        assert_eq!(place("Clé hidden-"), "Clé ".len());
        assert_eq!(place("Clé hidden-value"), "Clé [REDACTED_SECRET]".len());
        assert_eq!(
            place("Clé hidden-value, then"),
            "Clé [REDACTED_SECRET], then".len()
        );
        assert_eq!(place(shown), masked.len());
    }

    #[test]
    fn a_place_in_a_document_masking_rewrites_falls_before_the_document() {
        let mask = |text: &str| {
            let mut text = text.to_owned();
            swage_core::secret_masking::mask_record_text(&mut text, &["73918264".into()]);
            text
        };
        let place = |shown: &str, before: &str| {
            let masked = mask(shown);
            let place = place_once_masked(shown, &masked, before.len(), &mask);
            (masked[..place].to_owned(), masked[place..].to_owned())
        };
        let document = r#"{ "pin":73918264, "ok":true }"#;
        let rewritten = mask(document);
        assert!(!rewritten.contains(' '), "{rewritten}");
        assert_eq!(
            place(document, r#"{ "pin":73918264, "#),
            (String::new(), rewritten.clone())
        );
        assert_eq!(place(document, document), (rewritten, String::new()));
        assert_eq!(place(&format!("{document} Clé."), document).1, " Clé.");
    }
}

/// A correction applies only to the current attempt. A replacement
/// count must include earlier rounds again, while a later attempt cannot
/// supply a count that a previous attempt withdrew and never replaced.
#[derive(Default)]
struct TurnUsage {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    input: AttemptCount,
    output: AttemptCount,
}

#[derive(Default)]
struct AttemptCount {
    before: Option<u32>,
    withdrawn: bool,
    incomplete: bool,
}

impl AttemptCount {
    fn begin(&mut self, total: Option<u32>) {
        self.incomplete |= self.withdrawn;
        self.before = total;
        self.withdrawn = false;
    }

    fn add(&mut self, total: &mut Option<u32>, increment: Option<u32>, retract: bool) {
        if self.incomplete {
            return;
        }
        if retract {
            *total = None;
            self.withdrawn = true;
        }
        if let Some(value) = increment {
            if self.withdrawn {
                *total = self.before;
                self.withdrawn = false;
            }
            *total = Some(total.unwrap_or_default().saturating_add(value));
        }
    }
}

impl TurnUsage {
    fn begin_attempt(&mut self) {
        self.input.begin(self.input_tokens);
        self.output.begin(self.output_tokens);
    }

    fn add(&mut self, usage: &swage_core::TokenUsage) {
        use swage_core::TokenCount;
        self.input.add(
            &mut self.input_tokens,
            usage.input_tokens,
            usage.retracted.contains(&TokenCount::Input),
        );
        self.output.add(
            &mut self.output_tokens,
            usage.output_tokens,
            usage.retracted.contains(&TokenCount::Output),
        );
    }
}

#[test]
fn withdrawn_usage_can_only_be_restored_by_the_same_attempt() {
    use swage_core::{TokenCount, TokenUsage};
    for restore in [true, false] {
        let mut totals = TurnUsage::default();
        totals.add(&TokenUsage::new(7, 1));
        totals.begin_attempt();
        totals.add(&TokenUsage::new(10, 2));
        let mut partial = TokenUsage::reported(None, Some(3));
        partial.retract(TokenCount::Input);
        totals.add(&partial);
        assert_eq!(totals.input_tokens, None);
        if restore {
            totals.add(&TokenUsage::reported(Some(15), None));
            assert_eq!(totals.input_tokens, Some(22));
        }
        totals.begin_attempt();
        totals.add(&TokenUsage::new(4, 1));
        assert_eq!(totals.input_tokens, restore.then_some(26));
        assert_eq!(totals.output_tokens, Some(7));
    }
}

struct StreamRoundOutcome {
    incomplete_reason: Option<String>,
    /// What the provider said of a filtered reply, for the account the person reads.
    provider_explanation: Option<String>,
    text: String,
    tool_calls: Vec<ToolCall>,
    results: Vec<tool_call::SettledCall>,
    /// The round's reasoning in its provider's own form, sent back with the
    /// round unless the model is set to have none sent back: the adapter
    /// that returned it is the one that sends it, and only to the model on
    /// the provider that produced it.
    native_reasoning: Vec<swage_core::NativeReasoning>,
}

// ---------------------------------------------------------------------------
// Hook lifecycle
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Leak detection
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Shutdown
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Pre/post tool hook helpers
// ---------------------------------------------------------------------------

impl Agent {
    /// Dispatch `PreToolUse` to the hook registry.
    ///
    /// Returns [`PreToolUseOutcome::Proceed`] when no hook intervenes (or no
    /// registry is configured), [`PreToolUseOutcome::RequestApproval`] when a
    /// hook requests human review, or `Err(HookBlocked)` when a hook blocks
    /// the tool call outright.
    pub(crate) async fn dispatch_pre_tool_use(
        &self,
        tool_name: &str,
        params: &serde_json::Value,
    ) -> Result<PreToolUseOutcome, AgentError> {
        let Some(registry) = &self.hook_registry else {
            return Ok(PreToolUseOutcome::Proceed);
        };
        let event = swage_hook::HookEvent::PreToolUse {
            tool_name: tool_name.to_owned(),
            params: params.clone(),
        };
        match registry.dispatch(event).await {
            swage_hook::HookOutcome::Block(reason) => Err(AgentError::HookBlocked {
                hook: "PreToolUse".into(),
                reason,
            }),
            swage_hook::HookOutcome::RequestApproval {
                prompt,
                context,
                timeout,
            } => Ok(PreToolUseOutcome::RequestApproval {
                prompt,
                context,
                timeout,
            }),
            // Continue and ContinueModified both mean "proceed".
            _ => Ok(PreToolUseOutcome::Proceed),
        }
    }

    /// Dispatch `PostToolUse` to the hook registry.
    ///
    /// Informational only — the outcome is ignored. Returns immediately when
    /// no registry is configured.
    pub(crate) async fn dispatch_post_tool_use(
        &self,
        tool_name: &str,
        params: &serde_json::Value,
        result: &serde_json::Value,
    ) {
        let Some(registry) = &self.hook_registry else {
            return;
        };
        let event = swage_hook::HookEvent::PostToolUse {
            tool_name: tool_name.to_owned(),
            params: params.clone(),
            result: result.clone(),
        };
        // Fire and discard — PostToolUse cannot block execution.
        registry.dispatch(event).await;
    }
}

// ---------------------------------------------------------------------------
// Tool dispatch helper — used by process_turn_streaming
// ---------------------------------------------------------------------------

fn tool_dispatch_result(
    result: Result<ToolOutput, swage_core::ToolError>,
) -> Result<ToolDispatchResult, AgentError> {
    match result {
        Ok(output) => {
            let result_str = serde_json::to_string(&output.result).unwrap_or_default();
            let is_error = output.execution.outcome
                != swage_protocol::client::conversation::ToolOutcome::Succeeded;
            let mut result: ToolDispatchResult = (
                result_str,
                is_error,
                if is_error { "error" } else { "success" }.to_owned(),
            )
                .into();
            result.execution = output.execution;
            Ok(result)
        }
        Err(error) => {
            let mut result: ToolDispatchResult = (
                format_tool_error_for_model(&error),
                true,
                decided_status(&error).unwrap_or("error").to_string(),
            )
                .into();
            result.execution = error.execution();
            Ok(result)
        }
    }
}

/// The status of a call that failed with `error` over what it was or was not
/// allowed: the one a call decided by its own question has. `None` where the
/// call failed in some other way.
pub fn decided_status(error: &swage_core::ToolError) -> Option<&'static str> {
    use swage_core::ToolError;
    use swage_protocol::client::resource::RefusedBecause;

    match error.cause() {
        ToolError::WaitsForYes { .. } => Some("waiting"),
        ToolError::Declined { .. } => Some("rejected"),
        ToolError::ResourceRefused { refusal, .. } => {
            let because = |reason| {
                refusal
                    .lacks
                    .iter()
                    .any(|lacked| lacked.because == Some(reason))
            };
            Some(if because(RefusedBecause::Declined) {
                "rejected"
            } else if because(RefusedBecause::Unanswered) {
                "expired"
            } else if because(RefusedBecause::Waiting) {
                "waiting"
            } else {
                "refused"
            })
        }
        _ => None,
    }
}

/// Render a tool failure exactly as it will appear in the model's next message.
///
/// Tool implementations may use this boundary to verify that actionable error
/// detail survives the agent's compaction policy.
pub fn format_tool_error_for_model(error: &swage_core::ToolError) -> String {
    use swage_core::ToolError;

    let declined = |told: &str, done: &str| {
        format!(
            "{told}. {done} Do not ask again, or reach the same thing another way, unless they \
             tell you to. Do what does not depend on it, and say in your reply what that leaves \
             undone."
        )
    };
    const MAY_HAVE_RUN: &str = "The call may already have done part of its work before they were \
        asked, and that part has not been undone.";
    match error {
        ToolError::AfterExecution { source }
            if matches!(source.as_ref(), ToolError::InvalidParameters { .. }) =>
        {
            format!(
                "The operation ran before its result was rejected. {}",
                format_tool_error_for_model(source)
            )
        }
        ToolError::BeforeExecution { source }
            if let ToolError::Declined { told, .. } = source.as_ref() =>
        {
            declined(told, "The call did not run.")
        }
        ToolError::AfterExecution { source } | ToolError::ExecutionUncertain { source }
            if let ToolError::Declined { told, .. } = source.cause() =>
        {
            declined(told, MAY_HAVE_RUN)
        }
        // It says itself what was left undone.
        ToolError::ExecutionUncertain { source }
            if matches!(source.as_ref(), ToolError::WaitsForYes { .. }) =>
        {
            format_tool_error_for_model(source)
        }
        ToolError::ExecutionUncertain { source } => format!(
            "The operation may have run; completion is unconfirmed. {}",
            format_tool_error_for_model(source)
        ),
        ToolError::AfterExecution { source } | ToolError::BeforeExecution { source } => {
            format_tool_error_for_model(source)
        }
        ToolError::NotFound { name } => format!(
            "Tool error: `{name}` is not available. Use one of the advertised tools or continue without it."
        ),
        ToolError::InvalidParameters { name, message } => format!(
            "Tool error: invalid parameters for `{name}`: {}. Correct the arguments and retry.",
            compact_tool_error_detail(message).trim_end_matches('.')
        ),
        ToolError::ExecutionFailed { name, message } => format!(
            "Tool error: `{name}` failed: {}. Use the error detail to adjust the request or retry if appropriate.",
            compact_tool_error_detail(message)
        ),
        ToolError::Timeout { name, duration } => format!(
            "Tool error: `{name}` timed out after {duration:?}. Retry with a smaller or simpler request."
        ),
        ToolError::PermissionDenied { name, reason } => format!(
            "Tool error: `{name}` is not permitted for this turn ({reason}). Choose an allowed tool or ask for access."
        ),
        // The refuser's reason is its own account of what it will and will
        // not let through, so it reaches the model whole: every line, and
        // last, where nothing of the platform's follows it. The sentence
        // before it says what the reason cannot: that the call never
        // started. It names the refuser by what it does and no further.
        ToolError::Refused { name, reason } => {
            let refused = format!(
                "Tool error: `{name}` did not run. A check configured on this installation refused the call before it started, so none of it took effect."
            );
            match reason.as_deref().map(str::trim) {
                Some(reason) if !reason.is_empty() => {
                    format!("{refused} The reason it gave:\n{reason}")
                }
                _ => format!("{refused} It gave no reason."),
            }
        }
        // Data, whole, in the fields a command's result carries the same
        // refusal in, so the model learns one form.
        ToolError::ResourceRefused { refusal, .. } => {
            use swage_tool::run_access::{ABOUT_REFUSED, REFUSED, about_refused};

            serde_json::json!({
                REFUSED: refusal,
                ABOUT_REFUSED: about_refused(refusal, false),
            })
            .to_string()
        }
        // Whole, and with no word of trying again: the question is asked.
        ToolError::WaitsForYes { told, .. } => format!("{told}."),
        ToolError::Declined { told, .. } => declined(told, MAY_HAVE_RUN),
        ToolError::Withdrawn => format!("{error}."),
        ToolError::RequiresApproval { call } => format!(
            "Tool error: `{}` requires approval before it can run.",
            call.name
        ),
        ToolError::RequiresLocationApproval { request } => format!(
            "Tool error: `{}` requires {} approval for `{}` before it can run.",
            request.name, request.access, request.path
        ),
        ToolError::RequiresDelegation { request } => format!(
            "Tool error: `{}` requires delegation to `{}`, but delegation was not completed.",
            request.name, request.target_agent_id
        ),
    }
}

/// Maximum detail retained in a tool error sent to the model.
///
/// Producers that put structured guidance in errors must fit it within this
/// budget themselves, so compaction never silently changes its meaning.
pub const MAX_MODEL_TOOL_ERROR_DETAIL_CHARS: usize = 320;

/// How the account a reply cut short leaves on its thread begins. The reply
/// itself is marked incomplete, so the account says only why it stopped.
const STOPPED_EARLY_ACCOUNT_PREFIX: &str = "The reply stopped early:";

/// Why a reply was cut short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutShort {
    ByLength,
    ByContentFilter,
}

impl CutShort {
    /// Read back from the account the reply left on its thread; `None` for
    /// any other message.
    pub fn from_account(account: &str) -> Option<Self> {
        let account = account.strip_prefix(STOPPED_EARLY_ACCOUNT_PREFIX)?;
        Some(if account.contains("(content_filter)") {
            Self::ByContentFilter
        } else {
            Self::ByLength
        })
    }
}

fn compact_tool_error_detail(message: &str) -> String {
    let lines = message
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let first_line = lines.first().copied().unwrap_or("no further detail");
    let detail = if first_line.starts_with("Traceback")
        && let Some(last_line) = lines.last()
        && *last_line != first_line
    {
        format!("{first_line} {last_line}")
    } else {
        first_line.to_string()
    };
    let compact = detail.split_whitespace().collect::<Vec<_>>().join(" ");

    if compact.chars().count() <= MAX_MODEL_TOOL_ERROR_DETAIL_CHARS {
        return compact;
    }

    let mut shortened = compact
        .chars()
        .take(MAX_MODEL_TOOL_ERROR_DETAIL_CHARS.saturating_sub(3))
        .collect::<String>();
    shortened.push_str("...");
    shortened
}

/// How long a stopped call's nested calls are given to settle their own
/// records before the turn's ending settles what is left.
const NESTED_CALLS_SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

impl Agent {
    #[allow(clippy::too_many_arguments)]
    async fn race_tool_dispatch(
        &self,
        dispatcher: &ToolDispatcher,
        call: &ToolCall,
        action: &ToolCall,
        execution: &TurnExecutionContext,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
        ctx: &AgentToolContext,
        reviewed: bool,
        dispatch_started_at: std::time::Instant,
        ending_calls: &mut tool_call::CallEnding,
    ) -> Result<Result<ToolOutput, swage_core::ToolError>, AgentError> {
        let (questions, mut requests) = crate::tool_questions::channel();
        let mut ctx = ctx.clone();
        // Whether a call has to ask is settled before it does, by what the
        // session's preset lets through. So a session that asks about nothing
        // else can still be asked about what holds agents, and a turn nobody
        // attends leaves its question with the person.
        ctx.questions = Some(questions);
        enum DispatchStop {
            Turn,
            QuestionTimedOut,
            ReplyClosed,
        }
        let (cause, stopped) = {
            let dispatch = async {
                if reviewed {
                    dispatcher
                        .dispatch_approved(
                            &action.name,
                            action.arguments.clone(),
                            &ctx,
                            &self.config.agent_id,
                        )
                        .await
                } else {
                    dispatcher
                        .dispatch(
                            &action.name,
                            action.arguments.clone(),
                            &ctx,
                            &self.config.agent_id,
                        )
                        .await
                }
            };
            tokio::pin!(dispatch);
            let reports = ctx.progress.each_report(|mut message| {
                self.storage.registered_secret_values().mask(&mut message);
                let _ = event_tx.send(AgentEvent::ToolProgress {
                    call_id: call.call_id.clone(),
                    message: self.scan_output(&dispatcher.scan_output_text(&message)),
                });
            });
            tokio::pin!(reports);
            let cause = loop {
                // The stop is looked at first, so a call is never polled on
                // past a stop it has not been asked about.
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break DispatchStop::Turn,
                    mut result = &mut dispatch => {
                        if let Err(error) = &mut result {
                            dispatcher.explain_call_error(&ctx, error).await;
                        }
                        return Ok(result);
                    }
                    Some(request) = requests.recv() => {
                        match self.answer_tool_question(request, &ctx.stop, execution, event_tx, cancel_token, approval_scope).await {
                            Err(AgentError::Cancelled) if cancel_token.is_cancelled() => break DispatchStop::Turn,
                            Err(AgentError::Cancelled) if approval_scope.reply_closed() => break DispatchStop::ReplyClosed,
                            Err(AgentError::ToolQuestionTimedOut { .. }) => break DispatchStop::QuestionTimedOut,
                            // The turn is ending over something else: a Stop
                            // still being recorded, or another call's ending.
                            // This call is stopped with the turn, and says
                            // then what it had done.
                            Err(AgentError::Cancelled) => {
                                cancel_token.cancelled().await;
                                break DispatchStop::Turn;
                            }
                            result => result?,
                        }
                    }
                    never = &mut reports => match never {},
                }
            };
            if !matches!(cause, DispatchStop::Turn)
                || approval_scope.call_interruption.get().is_some()
            {
                // A question cut short is an interruption, even in a turn
                // nobody stopped, and so is what another call ended. Keep
                // nested calls from settling as Stop.
                ctx.progress.settle_nested_with_turn();
            }
            // Let dispatch unwind before reading its final progress report.
            (cause, crate::stopped_call::stop_call(&ctx, dispatch).await)
        };
        use crate::stopped_call::StoppedCall;
        let settles_nested = ctx.progress.nested_settles_with_turn();
        let stopped = match stopped {
            StoppedCall::Answered(result) if !settles_nested => return Ok(result),
            stopped => stopped,
        };
        // Calls it ran on the session's behalf settle their own records,
        // each with what it had done, possibly on another task: they are
        // given a moment to, so the turn is not told ended before them.
        if !ctx
            .progress
            .nested_calls_settled(NESTED_CALLS_SETTLE_LIMIT)
            .await
        {
            tracing::warn!(
                turn_id = %execution.turn_id,
                call_id = %call.call_id,
                "calls nested in a stopped call had not settled in time; the turn's ending settles them"
            );
        }
        if settles_nested {
            let ending =
                matches!(cause, DispatchStop::QuestionTimedOut).then_some(&mut *ending_calls);
            self.settle_unfinished_nested(dispatcher, &ctx.progress, event_tx, ending)
                .await;
        }
        let stopped = match (&cause, stopped) {
            (DispatchStop::Turn, StoppedCall::Answered(result)) => return Ok(result),
            (_, stopped) => stopped,
        };
        if matches!(cause, DispatchStop::ReplyClosed) {
            // Keep a tool's own result if it could answer the stop.
            // A refusal of the unanswered question, though, says nothing
            // about work done before it asked.
            return match stopped {
                StoppedCall::Answered(Ok(output)) => Ok(Ok(output)),
                _ => Err(AgentError::Cancelled),
            };
        }
        let execution_outcome = match stopped {
            StoppedCall::Answered(Ok(output)) => output.execution,
            StoppedCall::Answered(Err(_)) => ctx.stop.interrupted_execution(),
            StoppedCall::CutOff(execution) => execution,
        };
        approval_scope.taken.cut_off = Some(execution_outcome);
        if matches!(cause, DispatchStop::QuestionTimedOut) {
            return Err(AgentError::ToolQuestionTimedOut {
                execution: execution_outcome,
                account: ctx
                    .progress
                    .cut_short_account()
                    .map(|account| self.masked_account(dispatcher, account)),
            });
        }
        self.leave_to_the_turns_ending(
            call,
            execution,
            approval_scope,
            &ctx,
            execution_outcome,
            dispatch_started_at,
            ending_calls,
        )
        .await;
        Err(AgentError::Cancelled)
    }

    /// Settle `call`, which was stopped with its turn, having got as far as
    /// `execution_outcome`. The turn's ending writes it, by whoever holds the
    /// partial reply (`settle_stopped_turn_with_calls`), so its account,
    /// partial reply, state and idle thread land in one write.
    #[allow(clippy::too_many_arguments)]
    async fn leave_to_the_turns_ending(
        &self,
        call: &ToolCall,
        execution: &TurnExecutionContext,
        approval_scope: &TurnApprovalScope,
        ctx: &AgentToolContext,
        execution_outcome: swage_protocol::client::conversation::ToolExecution,
        started_at: std::time::Instant,
        ending_calls: &mut tool_call::CallEnding,
    ) {
        let duration_ms = started_at.elapsed().as_millis() as u64;
        let admitted_as = self.mask_admitted_invocation(ctx.admission.admitted_as(
            &call.name,
            &call.arguments,
            &execution_outcome,
        ));
        let (settlement, status) = match approval_scope.call_interruption.get() {
            Some(cause) => (
                cause.as_str(),
                swage_storage::store::INTERRUPTED_TOOL_STATUS,
            ),
            None => self.stopped_call_settlement(execution.turn_id).await,
        };
        // A hook or a final file write can be interrupted after the work
        // finished. The generic interruption says its outcome is unknown.
        let settlement = if settlement == swage_storage::store::INTERRUPTED_TOOL_RESULT {
            swage_storage::store::interrupted_call_result(execution_outcome.completion)
        } else {
            settlement
        };
        let result = swage_storage::store::cut_short_result(
            settlement,
            ctx.progress.cut_short_account().as_deref(),
        );
        let result = match &self.tool_dispatcher {
            Some(dispatcher) => self.masked_account(dispatcher, result),
            None => self.scan_output(&result),
        };
        if let Some(record_id) = ctx.tool_call_record_id {
            let model_result = swage_core::compact_tool_result_for_model_with_reference(
                &result,
                true,
                swage_core::tool_result_reference(
                    &execution.turn_id.to_string(),
                    &call.call_id,
                    Some(record_id),
                ),
            );
            ending_calls
                .settlements
                .push(swage_storage::model::ToolCallSettlement {
                    id: record_id,
                    result: result.clone(),
                    model_result,
                    status: status.to_owned(),
                    duration_ms: duration_ms as i64,
                    truncated: false,
                    total_bytes: None,
                    execution: Some(execution_outcome),
                    admitted_as: admitted_as.clone(),
                });
        }
        ending_calls.events.push(AgentEvent::ToolEnd {
            admitted_as,
            execution: Some(execution_outcome),
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            result: Value::String(result),
            status: status.to_string(),
            duration_ms: Some(duration_ms),
            parent_call_id: None,
        });
    }

    /// Show how the calls a turn ended on ended, once its ending has settled
    /// them. One that saved its own result first has shown that already.
    async fn show_call_ends(
        &self,
        turn_id: Uuid,
        ends: Vec<AgentEvent>,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    ) {
        if ends.is_empty() {
            return;
        }
        let records = self
            .storage
            .list_tool_calls_by_turn(turn_id)
            .await
            .inspect_err(|error| {
                tracing::warn!(%turn_id, %error,
                    "a turn's calls could not be read back; they are shown as its ending had them");
            })
            .unwrap_or_default();
        for end in ends {
            if let AgentEvent::ToolEnd {
                call_id, status, ..
            } = &end
            {
                let mut kept = records
                    .iter()
                    .filter(|record| record.call_id == *call_id)
                    .peekable();
                if kept.peek().is_some()
                    && kept.all(|record| record.status.as_ref() != Some(status))
                {
                    continue;
                }
            }
            let _ = event_tx.send(end);
        }
    }

    /// `text`, which tells what a call cut short had done in the tool's own
    /// words, as it may be recorded, shown and given to the model: with no
    /// stored secret in it, nor anything that looks like a credential.
    fn masked_account(&self, dispatcher: &ToolDispatcher, mut text: String) -> String {
        self.storage.registered_secret_values().mask(&mut text);
        self.scan_output(&dispatcher.scan_output_text(&text))
    }

    /// Settle the calls a running tool had made and left unfinished, each
    /// with how far it got. A question that ran out of time settles them in
    /// the turn's ending, and shows them with it. Otherwise the turn follows
    /// something else to its end, so they are settled and shown now.
    async fn settle_unfinished_nested(
        &self,
        dispatcher: &ToolDispatcher,
        progress: &swage_tool::context::CallProgress,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        mut ending: Option<&mut tool_call::CallEnding>,
    ) {
        use swage_protocol::client::conversation::ToolCompletion;
        use swage_storage::store;

        for nested in progress.unfinished_nested_calls() {
            let record = match self.storage.get_tool_call(nested.record_id).await {
                Ok(Some(record)) if record.status.is_none() => record,
                Ok(_) => continue,
                Err(error) => {
                    tracing::warn!(%error, record_id = %nested.record_id,
                        "a nested call's record could not be read; it is settled without what it had done");
                    continue;
                }
            };
            let execution = nested.execution;
            let reason = store::interrupted_call_result(
                execution.map_or(ToolCompletion::Unknown, |execution| execution.completion),
            );
            let result = self.masked_account(
                dispatcher,
                store::cut_short_result(reason, nested.account.as_deref()),
            );
            let (model_result, _) = store::started_call_settled_record(
                record.turn_id,
                &record.call_id,
                record.id,
                record.execution,
                &result,
                store::INTERRUPTED_TOOL_STATUS,
            );
            let settlement = swage_storage::model::ToolCallSettlement {
                id: record.id,
                result: result.clone(),
                model_result,
                status: store::INTERRUPTED_TOOL_STATUS.to_owned(),
                duration_ms: 0,
                truncated: false,
                total_bytes: None,
                execution,
                admitted_as: record.admitted_as.clone(),
            };
            let end = AgentEvent::ToolEnd {
                admitted_as: record.admitted_as,
                execution,
                call_id: record.call_id,
                tool_name: record.tool,
                result: Value::String(result),
                status: settlement.status.clone(),
                duration_ms: Some(0),
                parent_call_id: record.parent_call_id,
            };
            if let Some(ending) = ending.as_deref_mut() {
                ending.settlements.push(settlement);
                ending.events.push(end);
                continue;
            }
            let settled = self
                .storage
                .update_tool_call_result(
                    settlement.id,
                    &settlement.result,
                    &settlement.model_result,
                    &settlement.status,
                    settlement.duration_ms,
                    settlement.truncated,
                    settlement.total_bytes,
                    settlement.execution,
                    settlement.admitted_as,
                )
                .await;
            match settled {
                Ok(true) => {
                    let _ = event_tx.send(end);
                }
                // It saved its own result meanwhile, and showed it.
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, record_id = %nested.record_id,
                        "could not settle a nested call with its progress");
                }
            }
        }
    }

    /// How a call the cancel token cut off settles: if the turn already has a
    /// terminal state in storage it follows that state; otherwise shutdown's
    /// interruption settles it interrupted and a person's Stop cancels it.
    async fn stopped_call_settlement(&self, turn_id: Uuid) -> (&'static str, &'static str) {
        if let Ok(Some(turn)) = self.storage.get_turn(turn_id).await
            && turn.state.is_terminal()
        {
            return swage_storage::store::started_call_settlement(&turn.state);
        }
        if self
            .interruption
            .as_ref()
            .and_then(|reason| reason.get())
            .is_some()
        {
            return swage_storage::store::started_call_settlement(&TurnState::Interrupted);
        }
        swage_storage::store::started_call_settlement(&TurnState::Cancelled)
    }
    fn mask_admitted_invocation(
        &self,
        invocation: Option<swage_protocol::client::conversation::ToolInvocation>,
    ) -> Option<swage_protocol::client::conversation::ToolInvocation> {
        invocation.map(|invocation| {
            swage_tool::admission::masked(invocation, &self.storage.registered_secret_values())
        })
    }

    /// Record what was decided about what `subject` asks for, in the one form
    /// such a decision takes wherever it is made. A failed write refuses the
    /// request.
    pub(crate) async fn record_decision(
        &self,
        execution: &TurnExecutionContext,
        tool: &str,
        call_id: Option<&str>,
        subject: &QuestionSubject,
        decision: &Decision,
    ) -> Result<(), AgentError> {
        // A question about one act, such as loading a skill, is recorded
        // against the tool whose call it is.
        let resource = subject.resource().unwrap_or_else(|| {
            Resource::here(ResourceItem::Tool {
                name: tool.to_owned(),
            })
        });
        self.storage
            .create_audit_event(
                swage_storage::ResourceDecision {
                    session_id: Some(execution.session_id),
                    owner: QuestionOwner::Turn(execution.turn_id).into(),
                    tool,
                    call_id,
                    resource: Some(&resource),
                    standing: match decision {
                        Decision::Had => Standing::Has,
                        _ => Standing::MustAsk,
                    },
                    decision,
                    permission: self.config.permission_choice(),
                    limits_handed_on: None,
                }
                .into(),
            )
            .await?;
        Ok(())
    }

    /// Put a question about a call to the person, through
    /// [`Self::handle_approval_gate`], and record that it was asked and what
    /// came of it. A question a tool asks for itself is recorded by whoever
    /// asked it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn ask_about_call(
        &self,
        asking: Option<tokio::sync::OwnedMutexGuard<()>>,
        execution: &TurnExecutionContext,
        call_id: Option<&str>,
        subject: QuestionSubject,
        tool: &str,
        arguments: &Value,
        prompt: String,
        context: Option<Value>,
        timer: Option<swage_core::QuestionTimer>,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
    ) -> Result<crate::approval::ApprovalGateOutcome, AgentError> {
        use crate::approval::ApprovalGateOutcome;

        self.record_decision(execution, tool, call_id, &subject, &Decision::Asked)
            .await?;
        let context = swage_storage::model::with_tool_call_id(context, call_id);
        let outcome = self
            .handle_approval_gate(
                asking,
                execution,
                subject.clone(),
                Some(tool.to_owned()),
                Some(arguments.clone()),
                None,
                prompt,
                context,
                timer,
                event_tx,
                cancel_token,
                approval_scope,
            )
            .await?;
        let decision = match &outcome {
            ApprovalGateOutcome::Approved { scope, .. } => Decision::Allowed(*scope),
            ApprovalGateOutcome::Rejected { .. } => {
                Decision::Refused(Some(RefusedBecause::Declined))
            }
            ApprovalGateOutcome::Expired { .. } | ApprovalGateOutcome::TimedOut => {
                Decision::Refused(Some(RefusedBecause::Unanswered))
            }
            ApprovalGateOutcome::Waiting { .. } => Decision::Refused(Some(RefusedBecause::Waiting)),
            ApprovalGateOutcome::NobodyToAsk { .. } => {
                Decision::Refused(Some(RefusedBecause::NobodyToAsk))
            }
            // The turn was stopped with the question open.
            ApprovalGateOutcome::Interrupted => return Ok(outcome),
        };
        self.record_decision(execution, tool, call_id, &subject, &decision)
            .await?;
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_location_approval_and_dispatch(
        &self,
        dispatcher: &ToolDispatcher,
        call: &ToolCall,
        // The action the location is asked for: the invocation the
        // dispatcher handed to execution, which a hook may have rewritten
        // from the model's `call`. It is what the person is asked about and
        // what runs; it has passed the hook and every gate already, so it
        // runs again past both.
        action: &ToolCall,
        execution: &TurnExecutionContext,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
        ctx: &AgentToolContext,
        path: String,
        access: LocationAccess,
        holds: Option<String>,
        within_private: Option<String>,
        timeout_secs: Option<u64>,
        timeout_policy: Option<swage_core::ApprovalTimeoutPolicy>,
        dispatch_started_at: std::time::Instant,
        ending_calls: &mut tool_call::CallEnding,
    ) -> Result<ToolDispatchResult, AgentError> {
        // The call came back from execution having done nothing and waits
        // on the location: a call cut short now ran nothing, so its record
        // holds no handover until it is handed over again.
        ctx.stop
            .report_execution(swage_tool::call_stop::CutOff::NotStarted.execution());
        ctx.admission.withdraw().await;
        let timer = self.question_timer(
            swage_protocol::client::question::QuestionKind::Location,
            timeout_secs.map(std::time::Duration::from_secs),
            timeout_policy,
        );
        let prompt = match &holds {
            Some(holds) => format!("Approval required to {access} location: {path}\n\n{holds}"),
            None => format!("Approval required to {access} location: {path}"),
        };
        // The question is the location with the access the call asked for.
        // An answer the person has given passes this gate only where it
        // covers both, so a location allowed for reading is asked about
        // again before a call writes to it.
        let subject = QuestionSubject::Location {
            path: path.clone(),
            access,
        };
        let mut approved_ctx = ctx.clone();
        approved_ctx
            .allowed_paths
            .push(std::path::PathBuf::from(&path));

        if let Some(root) = approval_scope.location_root(&subject, within_private.as_deref()) {
            if approval_scope.reached_unanswered(&subject) {
                self.record_decision(
                    execution,
                    &action.name,
                    Some(&call.call_id),
                    &subject,
                    &Decision::Had,
                )
                .await?;
            }
            // The call runs through the root that grants it, which opens no
            // private place the person has not answered for.
            let mut granted_ctx = ctx.clone();
            granted_ctx.allowed_paths.push(root);
            return self
                .dispatch_into_locations(
                    dispatcher,
                    call,
                    action,
                    execution,
                    event_tx,
                    cancel_token,
                    approval_scope,
                    &granted_ctx,
                    dispatch_started_at,
                    ending_calls,
                )
                .await;
        }

        let reach = crate::judge::RequestedReach::Location {
            path: path.clone(),
            access,
        };
        // A judge the operator has not switched on is no judge: the person
        // is asked, and a turn nobody attends leaves the question with them.
        let judge = self
            .request_judge
            .as_ref()
            .filter(|judge| judge.is_configured() && !approval_scope.asks_before_changes);
        let Some(judge) = judge else {
            return self
                .ask_person_for_location(
                    dispatcher,
                    call,
                    action,
                    execution,
                    event_tx,
                    cancel_token,
                    approval_scope,
                    &approved_ctx,
                    within_private.as_deref(),
                    prompt,
                    subject,
                    timer.clone(),
                    dispatch_started_at,
                    ending_calls,
                )
                .await;
        };
        let judgement = self.judge_reach(judge, action, execution, &reach).await;
        let recording_failed = judgement.is_err();
        let judgement = judgement.unwrap_or_else(|error| {
            crate::judge::Judgement::unavailable(format!(
                "the judgement could not be recorded ({error})"
            ))
        });
        if recording_failed
            || approval_scope.routes_reach_to_judge()
            || (judgement.confident && judgement.verdict != crate::judge::JudgeVerdict::Unavailable)
        {
            let allowed = judgement.verdict == crate::judge::JudgeVerdict::Allowed;
            self.record_decision(
                execution,
                &action.name,
                Some(&call.call_id),
                &subject,
                &Decision::Judged { allowed },
            )
            .await?;
            if !allowed {
                let result: ToolDispatchResult = (
                    crate::judge::refused_feedback(&action.name, &reach, &judgement),
                    true,
                    "refused".to_string(),
                )
                    .into();
                return Ok(result);
            }
            return self
                .dispatch_into_locations(
                    dispatcher,
                    call,
                    action,
                    execution,
                    event_tx,
                    cancel_token,
                    approval_scope,
                    &approved_ctx,
                    dispatch_started_at,
                    ending_calls,
                )
                .await
                .map(|mut result| {
                    result.approval_note = Some(crate::judge::allowed_note(&reach, &judgement));
                    result
                });
        }

        self.ask_person_for_location(
            dispatcher,
            call,
            action,
            execution,
            event_tx,
            cancel_token,
            approval_scope,
            &approved_ctx,
            within_private.as_deref(),
            prompt,
            subject,
            timer,
            dispatch_started_at,
            ending_calls,
        )
        .await
    }

    /// Put a request for a location beyond the session's grants to the
    /// person, and run the call with the location added when they approve.
    #[allow(clippy::too_many_arguments)]
    async fn ask_person_for_location(
        &self,
        dispatcher: &ToolDispatcher,
        call: &ToolCall,
        action: &ToolCall,
        execution: &TurnExecutionContext,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
        approved_ctx: &AgentToolContext,
        within_private: Option<&str>,
        prompt: String,
        subject: QuestionSubject,
        timer: Option<swage_core::QuestionTimer>,
        dispatch_started_at: std::time::Instant,
        ending_calls: &mut tool_call::CallEnding,
    ) -> Result<ToolDispatchResult, AgentError> {
        use crate::approval::ApprovalGateOutcome;

        let asking = approval_scope
            .review_needed(Some(dispatcher), cancel_token, |scope| {
                scope.location_root(&subject, within_private).is_some()
            })
            .await?;
        let answer = if let Some(guard) = asking {
            match self
                .ask_about_call(
                    Some(guard),
                    execution,
                    Some(&call.call_id),
                    subject,
                    &action.name,
                    &action.arguments,
                    prompt,
                    None,
                    timer,
                    event_tx,
                    cancel_token,
                    approval_scope,
                )
                .await?
            {
                ApprovalGateOutcome::Approved { scope, .. } => Some(scope),
                ApprovalGateOutcome::Rejected { feedback } => {
                    return Ok((feedback, true, "rejected".to_string()).into());
                }
                ApprovalGateOutcome::Expired { feedback, .. } => {
                    return Ok((feedback, true, "expired".to_string()).into());
                }
                ApprovalGateOutcome::Waiting { feedback } => {
                    return Ok((feedback, true, "waiting".to_string()).into());
                }
                ApprovalGateOutcome::NobodyToAsk { feedback } => {
                    return Ok((feedback, true, "refused".to_string()).into());
                }
                ApprovalGateOutcome::TimedOut => return Err(AgentError::ApprovalTimedOut),
                ApprovalGateOutcome::Interrupted => return Err(AgentError::Cancelled),
            }
        } else {
            None
        };
        let result = self
            .dispatch_into_locations(
                dispatcher,
                call,
                action,
                execution,
                event_tx,
                cancel_token,
                approval_scope,
                approved_ctx,
                dispatch_started_at,
                ending_calls,
            )
            .await?;
        Ok(match answer {
            Some(scope) => crate::approval::with_user_approval_note(result, scope),
            None => result,
        })
    }

    /// Run the call with the locations it has reached so far, and put each
    /// further location it then asks for through the same gate: a call that
    /// changes files in several places asks about each place in turn rather
    /// than failing at the second. A location already in `reached_ctx` that
    /// the call still asks for is not asked about again; its refusal stands.
    /// `action` was handed to execution once already, so it runs past the
    /// hook and the permission gate: one call meets the hook once.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_into_locations(
        &self,
        dispatcher: &ToolDispatcher,
        call: &ToolCall,
        action: &ToolCall,
        execution: &TurnExecutionContext,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
        reached_ctx: &AgentToolContext,
        dispatch_started_at: std::time::Instant,
        ending_calls: &mut tool_call::CallEnding,
    ) -> Result<ToolDispatchResult, AgentError> {
        let result = self
            .race_tool_dispatch(
                dispatcher,
                call,
                action,
                execution,
                event_tx,
                cancel_token,
                approval_scope,
                reached_ctx,
                true,
                dispatch_started_at,
                ending_calls,
            )
            .await?;
        match result {
            Err(swage_core::ToolError::RequiresLocationApproval { request })
                if !reached_ctx.allowed_paths.iter().any(|reached| {
                    use std::path::Path;
                    swage_tool::filesystem_authority::FilesystemAuthority::root_covers(
                        reached,
                        Path::new(&request.path),
                        request.within_private.as_deref().map(Path::new),
                    )
                }) =>
            {
                let swage_core::LocationRequest {
                    path,
                    access,
                    holds,
                    within_private,
                    timeout_secs,
                    timeout_policy,
                    ..
                } = *request;
                Box::pin(self.handle_location_approval_and_dispatch(
                    dispatcher,
                    call,
                    action,
                    execution,
                    event_tx,
                    cancel_token,
                    approval_scope,
                    reached_ctx,
                    path,
                    access,
                    holds,
                    within_private,
                    timeout_secs,
                    timeout_policy,
                    dispatch_started_at,
                    ending_calls,
                ))
                .await
            }
            result => tool_dispatch_result(result),
        }
    }

    /// Put a request beyond the session's grants to the judge and record the
    /// judgement. A judgement that cannot be recorded reads as a refusal: a
    /// judgement that leaves no record is one the operator cannot see.
    async fn judge_reach(
        &self,
        judge: &crate::judge::SharedRequestJudge,
        call: &ToolCall,
        execution: &TurnExecutionContext,
        reach: &crate::judge::RequestedReach,
    ) -> Result<crate::judge::Judgement, AgentError> {
        use crate::judge::{JudgeRequest, Judgement};

        let justification = crate::judge::justification_from_arguments(&call.arguments);
        // The task the turn was given, from the turn's own record: the
        // judge weighs the request and the agent's account against it. A
        // record that cannot be read leaves the judge without it, which is
        // no judgement and so a refusal.
        let task = match self.storage.get_turn(execution.turn_id).await {
            Ok(turn) => Ok(turn
                .and_then(|turn| turn.user_input)
                .map(|input| crate::judge::task_excerpt(&input))),
            Err(error) => Err(format!(
                "the turn's task could not be read for the judge: {error}"
            )),
        };
        let judgement = match task {
            Err(reason) => Judgement::unavailable(reason),
            Ok(task) => {
                judge
                    .judge(JudgeRequest {
                        session_id: execution.session_id,
                        turn_id: execution.turn_id,
                        agent_id: self.config.agent_id.clone(),
                        tool_name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        justification: justification.clone(),
                        task,
                        reach: reach.clone(),
                    })
                    .await
            }
        };
        // The judgement is part of the local record (C15, C68): it is written
        // before the request can run, and a failed write refuses the request.
        let recorded = self
            .storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(execution.session_id),
                entity_kind: "turn".into(),
                entity_id: execution.turn_id.to_string(),
                event_kind: "request_judged".into(),
                summary: format!(
                    "{} {} for {}: {}",
                    judgement.verdict.as_str(),
                    reach.summary(),
                    call.name,
                    judgement.reason
                ),
                metadata: serde_json::json!({
                    "tool": call.name,
                    "call_id": call.call_id,
                    "arguments": call.arguments,
                    "reach": reach,
                    "justification": justification,
                    "verdict": judgement.verdict.as_str(),
                    "reason": judgement.reason,
                    "judge": judgement.judge,
                    "confident": judgement.confident,
                }),
            })
            .await;
        recorded?;
        Ok(judgement)
    }

    /// One-line display headline for a call, from the tool's declared
    /// display hints (`ToolDisplayHints`). None without a dispatcher, a
    /// hint, or a scalar value at the hinted parameter — consumers then use
    /// their generic rendering.
    fn tool_display_summary(&self, call: &ToolCall) -> Option<String> {
        self.tool_dispatcher
            .as_ref()?
            .display_summary(&call.name, &call.arguments)
    }

    /// What a person is asked to allow before `call` runs, for a gate that
    /// asks before the dispatcher has the call (a pre-tool hook's request),
    /// and the question: what would run, the gate's own `prompt` beneath it,
    /// and what the tool would have the person know beneath that. A call the dispatcher pauses carries its own subject
    /// (`ToolError::RequiresApproval`). An error refuses the call with
    /// nobody asked. With no dispatcher no call runs, and the question is
    /// about the tool as named.
    async fn hook_question(
        &self,
        call: &ToolCall,
        ctx: &AgentToolContext,
        prompt: String,
    ) -> Result<(QuestionSubject, String), swage_core::ToolError> {
        let Some(dispatcher) = &self.tool_dispatcher else {
            let subject = QuestionSubject::ToolCall {
                tool: call.name.clone(),
                action: None,
            };
            return Ok((subject, prompt));
        };
        let subject = dispatcher
            .review_subject(&call.name, &call.arguments, ctx)
            .await?;
        let prompt = dispatcher
            .hook_prompt(&call.name, &prompt, &call.arguments, ctx)
            .await;
        Ok((subject, prompt))
    }

    /// A tool's result with the images it returns taken out for the model
    /// (`swage_tool::result_images`): the result as text, each image entry
    /// naming the copy its image was saved at, and the images. A result
    /// naming none is returned as it came, and one whose images this turn's
    /// model is not sent says so.
    fn take_result_images(&self, content: &str) -> (String, Vec<swage_core::ToolResultImage>) {
        let Ok(mut result) = serde_json::from_str::<Value>(content) else {
            return (content.to_owned(), Vec::new());
        };
        if result
            .get(swage_tool::result_images::RESULT_IMAGES_FIELD)
            .is_none_or(|images| !images.is_array())
        {
            return (content.to_owned(), Vec::new());
        }
        let images = swage_tool::result_images::settled_result_images(&mut result);
        if !images.is_empty() && self.result_images_carried() == 0 {
            swage_tool::result_images::note_images_not_shown(&mut result);
        }
        (
            serde_json::to_string(&result).unwrap_or_else(|_| content.to_owned()),
            images,
        )
    }

    /// Carry the most recent tool-result images in `messages` as images,
    /// each read from the copy saved among this turn's tool output, and the
    /// rest as the text naming where each is saved. A model that reads no
    /// images is carried none, whatever the count.
    fn carry_recent_result_images(&self, messages: &mut [ChatMessage]) {
        let tool_output_root = self.tool_output_root();
        let count = self.result_images_carried();
        swage_core::carry_recent_result_images(messages, count, &mut |image| {
            swage_tool::result_images::load_saved_result_image(image, &tool_output_root)
        });
    }

    /// Give the last of `images`, those of the one result `content`, their
    /// bytes, as many as this turn's model is sent, and leave out the rest,
    /// which `content` then names.
    fn load_carried_images(
        &self,
        content: &mut String,
        images: &mut Vec<swage_core::ToolResultImage>,
    ) {
        let tool_output_root = self.tool_output_root();
        let count = self.result_images_carried();
        swage_core::carry_result_images(content, images, count, &mut |image| {
            swage_tool::result_images::load_saved_result_image(image, &tool_output_root)
        });
        images.retain(|image| image.data.is_some());
    }

    /// Where this turn's tool output, and so the copy of each image a result
    /// returned, is saved.
    fn tool_output_root(&self) -> std::path::PathBuf {
        self.config
            .tool_output_directory
            .as_deref()
            .unwrap_or(&self.config.working_directory)
            .join(swage_tool::context::TOOL_OUTPUT_ROOT)
    }

    /// How many tool-result images a request carries to this turn's model.
    fn result_images_carried(&self) -> usize {
        if self.config.reads_images {
            self.config.recent_result_images as usize
        } else {
            0
        }
    }

    /// Dispatch a single tool call through the dispatcher, handling the
    /// config-driven approval gate when `RequiresApproval` is returned.
    ///
    /// `admission` is the raised call's own: every dispatch made here for
    /// the call, the first and any that follows an approval, runs under a
    /// context that reports into it.
    ///
    /// Returns the payload, status and approval feedback on normal completion
    /// (including rejections), or `Err` when the turn must be interrupted
    /// (timeout with interrupt policy, or storage errors).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_tool_call(
        &self,
        call: &ToolCall,
        execution: &TurnExecutionContext,
        current_context: &[ChatMessage],
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
        record_id: Option<Uuid>,
        admission: &swage_tool::admission::Admission,
    ) -> Result<ToolDispatchResult, AgentError> {
        let mut ending_calls = tool_call::CallEnding::default();
        self.dispatch_tool_call_in_turn(
            call,
            execution,
            current_context,
            event_tx,
            cancel_token,
            approval_scope,
            &mut self.tool_context(call, execution, record_id, admission),
            &mut ending_calls,
        )
        .await
    }

    /// The context a raised call is reviewed and dispatched under. Every one
    /// made for the call shares its `admission`.
    fn tool_context(
        &self,
        call: &ToolCall,
        execution: &TurnExecutionContext,
        record_id: Option<Uuid>,
        admission: &swage_tool::admission::Admission,
    ) -> AgentToolContext {
        let ctx = AgentToolContext::new(
            &self.config.agent_id,
            execution.session_id.to_string(),
            self.config.working_directory.clone(),
        )
        .with_call_id(call.call_id.clone())
        .with_turn_id(execution.turn_id)
        .with_thread_id(execution.thread_id);
        AgentToolContext {
            tool_call_record_id: record_id,
            admission: admission.clone(),
            allowed_paths: self.config.standing_paths(),
            tool_output_directory: self.config.tool_output_directory.clone(),
            result_images_carried: Some(self.result_images_carried()),
            ..ctx
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_tool_call_in_turn(
        &self,
        call: &ToolCall,
        execution: &TurnExecutionContext,
        current_context: &[ChatMessage],
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
        ctx: &mut AgentToolContext,
        ending_calls: &mut tool_call::CallEnding,
    ) -> Result<ToolDispatchResult, AgentError> {
        approval_scope.taken.cut_off = None;
        let outputs = ctx
            .tool_call_record_id
            .map(|_| swage_tool::output::PendingOutputs::track(&mut ctx.stop));
        let admission = &ctx.admission;
        let outcome = Box::pin(self.dispatch_tool_call_in_turn_inner(
            call,
            ctx,
            execution,
            current_context,
            event_tx,
            cancel_token,
            approval_scope,
            admission,
            ending_calls,
        ))
        .await;
        // Refund one-time answers only when this call is proven not to have
        // run. A call cut off or failing after execution started may already
        // have performed side effects, so its one-time approval stays spent.
        let taken = std::mem::take(&mut approval_scope.taken);
        let did_not_run = match &outcome {
            Ok(result) => {
                result.execution.completion
                    == swage_protocol::client::conversation::ToolCompletion::NotRun
            }
            Err(_) => match taken.cut_off {
                Some(execution) => {
                    execution.completion
                        == swage_protocol::client::conversation::ToolCompletion::NotRun
                }
                None => {
                    ctx.stop.interrupted_execution().completion
                        == swage_protocol::client::conversation::ToolCompletion::NotRun
                        && admission.admitted().is_none()
                }
            },
        };
        if did_not_run
            && !taken.answers.is_empty()
            && let Some(dispatcher) = &self.tool_dispatcher
        {
            let ids = taken.answers.into_iter().map(|(id, _)| id).collect();
            dispatcher
                .give_back_answers(ids, &self.question_context(execution))
                .await;
        }
        outcome.map(|mut result| {
            result.outputs = outputs;
            result
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_tool_call_in_turn_inner(
        &self,
        call: &ToolCall,
        ctx: &AgentToolContext,
        execution: &TurnExecutionContext,
        current_context: &[ChatMessage],
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
        admission: &swage_tool::admission::Admission,
        ending_calls: &mut tool_call::CallEnding,
    ) -> Result<ToolDispatchResult, AgentError> {
        // Emit ToolStart — client can render a "running…" indicator.
        let _ = event_tx.send(AgentEvent::ToolStart {
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            arguments: call.arguments.clone(),
            display_summary: self.tool_display_summary(call),
        });

        let Some(ref dispatcher) = self.tool_dispatcher else {
            return Ok((
                "no tool dispatcher configured".to_string(),
                true,
                "error".to_string(),
            )
                .into());
        };

        let dispatch_started_at = std::time::Instant::now();
        match self
            .race_tool_dispatch(
                dispatcher,
                call,
                call,
                execution,
                event_tx,
                cancel_token,
                approval_scope,
                ctx,
                false,
                dispatch_started_at,
                ending_calls,
            )
            .await?
        {
            Ok(output) => tool_dispatch_result(Ok(output)),
            Err(swage_core::ToolError::RequiresApproval { call: paused }) => {
                let swage_core::PausedCall {
                    name: gated_name,
                    arguments: gated_arguments,
                    subject,
                    timeout_secs,
                    timeout_policy,
                } = *paused;
                // Config-driven approval gate. The call the gate paused is
                // the one the dispatcher's gates saw — a hook may have
                // rewritten the model's — so the approval, and the approved
                // dispatch, are of that call rather than the raised one.
                use crate::approval::ApprovalGateOutcome;
                let timer = self.question_timer(
                    swage_protocol::client::question::QuestionKind::ToolCall,
                    timeout_secs.map(std::time::Duration::from_secs),
                    timeout_policy,
                );
                let gated_call = ToolCall {
                    name: gated_name.clone(),
                    arguments: gated_arguments.clone(),
                    ..call.clone()
                };
                let asking = approval_scope
                    .review_needed(Some(dispatcher), cancel_token, |scope| {
                        scope.allows(&subject)
                            && !dispatcher.asks_each_time(&subject, &gated_name, &gated_arguments)
                    })
                    .await?;
                if asking.is_none() {
                    match self
                        .race_tool_dispatch(
                            dispatcher,
                            call,
                            &gated_call,
                            execution,
                            event_tx,
                            cancel_token,
                            approval_scope,
                            ctx,
                            true,
                            dispatch_started_at,
                            ending_calls,
                        )
                        .await?
                    {
                        Ok(output) => return tool_dispatch_result(Ok(output)),
                        Err(swage_core::ToolError::RequiresLocationApproval { request }) => {
                            let swage_core::LocationRequest {
                                path,
                                access,
                                holds,
                                within_private,
                                timeout_secs,
                                timeout_policy,
                                ..
                            } = *request;
                            return self
                                .handle_location_approval_and_dispatch(
                                    dispatcher,
                                    call,
                                    &gated_call,
                                    execution,
                                    event_tx,
                                    cancel_token,
                                    approval_scope,
                                    ctx,
                                    path,
                                    access,
                                    holds,
                                    within_private,
                                    timeout_secs,
                                    timeout_policy,
                                    dispatch_started_at,
                                    ending_calls,
                                )
                                .await;
                        }
                        Err(swage_core::ToolError::RequiresDelegation { request }) => {
                            return self
                                .run_delegation(
                                    *request,
                                    call,
                                    execution,
                                    current_context,
                                    event_tx,
                                    cancel_token,
                                )
                                .await;
                        }
                        Err(e) => {
                            return tool_dispatch_result(Err(e));
                        }
                    }
                }

                let prompt = dispatcher
                    .approval_prompt(&gated_name, None, &gated_arguments, ctx)
                    .await;
                let context = dispatcher
                    .question_context(&gated_name, &gated_arguments, None, ctx)
                    .await;
                match self
                    .ask_about_call(
                        asking,
                        execution,
                        Some(&call.call_id),
                        subject,
                        &gated_name,
                        &gated_arguments,
                        prompt,
                        context,
                        timer,
                        event_tx,
                        cancel_token,
                        &mut *approval_scope,
                    )
                    .await?
                {
                    ApprovalGateOutcome::Approved { scope, login_marks } => {
                        // Re-dispatch skipping the permission check.
                        admission.allow(login_marks);
                        let result = match self
                            .race_tool_dispatch(
                                dispatcher,
                                call,
                                &gated_call,
                                execution,
                                event_tx,
                                cancel_token,
                                approval_scope,
                                ctx,
                                true,
                                dispatch_started_at,
                                ending_calls,
                            )
                            .await?
                        {
                            Ok(output) => tool_dispatch_result(Ok(output)),
                            Err(swage_core::ToolError::RequiresLocationApproval { request }) => {
                                let swage_core::LocationRequest {
                                    path,
                                    access,
                                    holds,
                                    within_private,
                                    timeout_secs,
                                    timeout_policy,
                                    ..
                                } = *request;
                                self.handle_location_approval_and_dispatch(
                                    dispatcher,
                                    call,
                                    &gated_call,
                                    execution,
                                    event_tx,
                                    cancel_token,
                                    approval_scope,
                                    ctx,
                                    path,
                                    access,
                                    holds,
                                    within_private,
                                    timeout_secs,
                                    timeout_policy,
                                    dispatch_started_at,
                                    ending_calls,
                                )
                                .await
                            }
                            Err(swage_core::ToolError::RequiresDelegation { request }) => {
                                self.run_delegation(
                                    *request,
                                    call,
                                    execution,
                                    current_context,
                                    event_tx,
                                    cancel_token,
                                )
                                .await
                            }
                            Err(e) => tool_dispatch_result(Err(e)),
                        };
                        result.map(|result| crate::approval::with_user_approval_note(result, scope))
                    }
                    ApprovalGateOutcome::Rejected { feedback } => {
                        Ok((feedback, true, "rejected".to_string()).into())
                    }
                    ApprovalGateOutcome::Expired { feedback, .. } => {
                        Ok((feedback, true, "expired".to_string()).into())
                    }
                    ApprovalGateOutcome::Waiting { feedback } => {
                        Ok((feedback, true, "waiting".to_string()).into())
                    }
                    ApprovalGateOutcome::NobodyToAsk { feedback } => {
                        Ok((feedback, true, "refused".to_string()).into())
                    }
                    ApprovalGateOutcome::TimedOut => Err(AgentError::ApprovalTimedOut),
                    ApprovalGateOutcome::Interrupted => Err(AgentError::Cancelled),
                }
            }
            Err(swage_core::ToolError::RequiresLocationApproval { request }) => {
                let swage_core::LocationRequest {
                    path,
                    access,
                    holds,
                    within_private,
                    timeout_secs,
                    timeout_policy,
                    ..
                } = *request;
                // A location is asked for from inside the call's execution,
                // so the call has already passed the hook and every gate:
                // what the person is asked about, and what runs once they
                // answer, is the invocation handed to execution.
                let admitted = ctx.admission.admitted().map_or_else(
                    || call.clone(),
                    |admitted| ToolCall {
                        name: admitted.tool,
                        arguments: admitted.arguments,
                        ..call.clone()
                    },
                );
                self.handle_location_approval_and_dispatch(
                    dispatcher,
                    call,
                    &admitted,
                    execution,
                    event_tx,
                    cancel_token,
                    approval_scope,
                    ctx,
                    path,
                    access,
                    holds,
                    within_private,
                    timeout_secs,
                    timeout_policy,
                    dispatch_started_at,
                    ending_calls,
                )
                .await
            }
            // --- Tool-as-delegation: the LLM invoked the delegate tool ---
            Err(swage_core::ToolError::RequiresDelegation { request }) => {
                self.run_delegation(
                    *request,
                    call,
                    execution,
                    current_context,
                    event_tx,
                    cancel_token,
                )
                .await
            }
            Err(e) => tool_dispatch_result(Err(e)),
        }
    }

    /// Run the delegation a `delegate` call asked for — whether the call ran
    /// at once or after its question was answered — suspending the turn
    /// while the child works.
    async fn run_delegation(
        &self,
        request: swage_core::DelegationRequest,
        call: &ToolCall,
        execution: &TurnExecutionContext,
        current_context: &[ChatMessage],
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
    ) -> Result<ToolDispatchResult, AgentError> {
        let swage_core::DelegationRequest {
            name: _,
            target_agent_id,
            task,
            task_definition,
            cwd,
            isolation,
            skills,
            child,
            composition,
            completion_mode,
            light_work,
        } = request;
        let handler = match &self.delegation_handler {
            Some(h) => h.clone(),
            None => {
                return Ok((
                    "delegation is not available — no delegation handler configured".to_string(),
                    true,
                    "error".to_string(),
                )
                    .into());
            }
        };

        let Some(topic_id) = execution.topic_id else {
            return Ok((
                "delegation is not available — topic context is missing".to_string(),
                true,
                "error".to_string(),
            )
                .into());
        };

        let transferred = crate::context_transfer::transfer_context_async(
            &self.context_transfer_config,
            &target_agent_id,
            current_context,
            Some(self.provider.as_ref()),
            self.config.model_id.as_deref(),
        )
        .await;
        let transferred_context = if transferred.messages.is_empty() {
            None
        } else {
            serde_json::to_value(&transferred.messages).ok()
        };

        // Suspend the parent turn — durable state so restart recovery
        // can find it and resume it. The mark is what selects the
        // turn for resumption, so a delegation whose wait cannot be
        // recorded is not started: the model is told, and the turn
        // goes on as it was.
        if let Err(error) = self
            .storage
            .update_turn_state(execution.turn_id, TurnState::Delegating)
            .await
        {
            return Ok(ToolDispatchResult {
                outputs: None,
                content: format!(
                    "delegation not started: the turn's wait could not be recorded ({error}); a restart could not resume it"
                ),
                is_error: true,
                status: "error".to_string(),
                approval_note: None,
                delivered: false,
                execution: swage_protocol::client::conversation::ToolExecution::refused(),
            });
        }

        // Emit DelegationStarted event so clients can track progress.
        let _ = event_tx.send(AgentEvent::DelegationStarted {
            target_agent_id: target_agent_id.clone(),
            task: task.clone(),
        });

        // Run the delegation — this may take significant time.
        let delegation_result = handler
            .handle_delegation(
                &target_agent_id,
                &task,
                task_definition.as_deref(),
                transferred_context,
                cwd,
                isolation,
                skills,
                child.as_deref(),
                *composition,
                &call.call_id,
                &self.config.agent_id,
                execution.turn_id,
                topic_id,
                cancel_token.clone(),
                completion_mode,
                light_work,
            )
            .await;

        if !cancel_token.is_cancelled() {
            self.storage
                .update_turn_state(execution.turn_id, TurnState::Processing)
                .await?;
        }

        match delegation_result {
            Ok(crate::delegation::DelegationOutcome::Completed(result)) => {
                let incomplete_reason = result
                    .get("incomplete_reason")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                // A child that ended in error answers with `error`
                // in place of a response, and one stopped says that too.
                let child_error = result.get("error").and_then(Value::as_str);
                let cut_short = cancel_token.is_cancelled()
                    || result.get("stopped").and_then(Value::as_bool) == Some(true);
                let _ = event_tx.send(AgentEvent::DelegationCompleted {
                    incomplete_reason: incomplete_reason.clone(),
                    target_agent_id: target_agent_id.clone(),
                    success: incomplete_reason.is_none() && child_error.is_none(),
                });
                let result_str = serde_json::to_string(&result).unwrap_or_default();
                let mut delivered: ToolDispatchResult = match child_error {
                    None => (result_str, false, "success".to_string()).into(),
                    Some(_) if cut_short => {
                        let mut cancelled: ToolDispatchResult = (
                            result_str,
                            true,
                            swage_storage::store::CANCELLED_TOOL_STATUS.to_string(),
                        )
                            .into();
                        cancelled.execution = swage_protocol::client::conversation::ToolExecution {
                            outcome: swage_protocol::client::conversation::ToolOutcome::Cancelled,
                            stage:
                                swage_protocol::client::conversation::ToolExecutionStage::Finished,
                            completion:
                                swage_protocol::client::conversation::ToolCompletion::Confirmed,
                        };
                        cancelled
                    }
                    Some(_) => {
                        let mut failed: ToolDispatchResult =
                            (result_str, true, "error".to_string()).into();
                        failed.execution =
                            swage_protocol::client::conversation::ToolExecution::failed();
                        failed
                    }
                };
                delivered.delivered = true;
                Ok(delivered)
            }
            Ok(crate::delegation::DelegationOutcome::Detached(detached)) => {
                // The delegate has started, not completed. The actual
                // child completion is represented by the durable Result
                // message correlated to delegate_message_id.
                let result_str = serde_json::to_string(&detached.tool_output()).unwrap_or_default();
                Ok((result_str, false, "success".to_string()).into())
            }
            Err(e) => {
                let _ = event_tx.send(AgentEvent::DelegationCompleted {
                    incomplete_reason: None,
                    target_agent_id: target_agent_id.clone(),
                    success: false,
                });
                Ok((format!("delegation failed: {e}"), true, "error".to_string()).into())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Approval gate — human-in-the-loop tool approval
// ---------------------------------------------------------------------------

impl Agent {
    /// What a turn's gates pass before anything is asked in it. The
    /// session's preset, or permissions skipped at the gateway, may
    /// pre-approve every gate. None changes dispatcher grant decisions.
    fn starting_approval_scope(&self) -> TurnApprovalScope {
        TurnApprovalScope::for_choice(
            self.config.remembered_answers.clone(),
            self.config.permission_choice(),
            self.config.skip_permissions,
            self.config.approval_prompts_enabled,
        )
    }

    async fn resume_after_approval_decision(
        &self,
        approval_id: Uuid,
        turn_id: Uuid,
        state: swage_storage::model::ApprovalState,
        reason: Option<&str>,
    ) -> Result<bool, AgentError> {
        if !self
            .storage
            .update_approval_state(approval_id, state.clone(), reason)
            .await?
        {
            // The gateway settles human decisions before delivering them.
            // A timeout or conflicting decision must never resume the gate.
            let matches_decision = self
                .storage
                .get_approval(approval_id)
                .await?
                .is_some_and(|approval| approval.state == state);
            let awaiting = self
                .storage
                .get_turn(turn_id)
                .await?
                .is_some_and(|turn| turn.state == TurnState::AwaitingApproval);
            if !matches_decision || !awaiting {
                return Ok(false);
            }
        }
        self.storage
            .update_turn_state(turn_id, TurnState::Processing)
            .await?;
        Ok(true)
    }

    async fn interrupt_approval_gate(
        &self,
        approval_id: Uuid,
        reason: &str,
        cancelled: bool,
    ) -> Result<crate::approval::ApprovalGateOutcome, AgentError> {
        // This question alone ends, and one left to its conversation meanwhile
        // goes on waiting there. A wait also ends when the gateway stops or
        // whoever asked withdraws the question, neither of which stops the
        // work: whoever does stop it records that.
        self.storage
            .update_approval_state(
                approval_id,
                swage_storage::model::ApprovalState::Expired,
                Some(reason),
            )
            .await?;
        // The turn is ended by whoever holds its partial reply, in the same
        // write as that reply (`end_turn_with_reply`).
        Ok(if cancelled {
            crate::approval::ApprovalGateOutcome::Interrupted
        } else {
            crate::approval::ApprovalGateOutcome::TimedOut
        })
    }

    /// The timer a question of `kind` runs under: the one its asker set
    /// (a tool's own entry in `require_approval`, a hook's request), or else
    /// the turn's timer for that kind. `None` waits until answered.
    pub(crate) fn question_timer(
        &self,
        kind: swage_protocol::client::question::QuestionKind,
        asker_timeout: Option<std::time::Duration>,
        asker_policy: Option<swage_core::ApprovalTimeoutPolicy>,
    ) -> Option<swage_core::QuestionTimer> {
        use swage_config::QuestionTimers;
        let timers = &self.config.question_timers;
        let after = asker_timeout.or(timers.timer_for(kind).map(|timer| timer.after))?;
        Some(swage_core::QuestionTimer {
            after,
            policy: asker_policy.unwrap_or_else(|| timers.policy_for(kind)),
        })
    }

    /// Where this turn's questions are asked.
    fn question_place(&self, execution: &TurnExecutionContext) -> QuestionPlace {
        QuestionPlace {
            session_id: execution.session_id,
            turn_id: Some(execution.turn_id),
            ..self.config.question_place.clone()
        }
    }

    /// The context a question of this turn's is weighed and left under,
    /// whichever call raised it.
    fn question_context(&self, execution: &TurnExecutionContext) -> AgentToolContext {
        AgentToolContext::new(
            &self.config.agent_id,
            execution.session_id.to_string(),
            self.config.working_directory.clone(),
        )
        .with_turn_id(execution.turn_id)
        .with_thread_id(execution.thread_id)
    }

    /// Put a question to the person: create the approval request with its
    /// subject and the answers that subject offers here, transition the turn
    /// to `AwaitingApproval`, emit an `ApprovalRequired` event, then wait
    /// for a decision on a oneshot channel (racing against a timeout).
    ///
    /// Every gate of the turn asks through this one method, whatever it asks
    /// about. An allowing answer given with a remembered scope is kept in
    /// `approval_scope` for the gates still to come; the gateway keeps it
    /// beyond the turn.
    ///
    /// A yes the person gave earlier, while nothing was waiting on it,
    /// answers at once. A turn nobody attends does not wait: its question is
    /// left with the person and the turn goes on without the answer. Neither
    /// does one whose question the person has already.
    ///
    /// Where the answer is anything but yes, the call does not run, and
    /// answers taken for it at an earlier gate are given back.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_approval_gate(
        &self,
        asking: Option<tokio::sync::OwnedMutexGuard<()>>,
        execution: &TurnExecutionContext,
        subject: QuestionSubject,
        tool_name: Option<String>,
        tool_arguments: Option<serde_json::Value>,
        hook_name: Option<String>,
        prompt: String,
        context: Option<serde_json::Value>,
        clock: impl Into<swage_tool::question::QuestionClock>,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
    ) -> Result<crate::approval::ApprovalGateOutcome, AgentError> {
        // Hold the turn's question until the answer is recorded. When
        // a program withdraws one call, keep it until the view is also
        // restored, so a second question cannot be cleared by the first.
        let asking = match asking {
            Some(guard) => guard,
            None => approval_scope.wait_to_ask(cancel_token).await?,
        };
        let raised = tool_name.clone().zip(tool_arguments.clone());
        approval_scope.taken.asked(raised.as_ref(), &subject);
        let outcome = self
            .ask_at_gate(
                asking,
                execution,
                subject,
                tool_name,
                tool_arguments,
                hook_name,
                prompt,
                context,
                clock.into(),
                event_tx,
                cancel_token,
                approval_scope,
            )
            .await;
        let allowed = matches!(
            outcome,
            Ok(crate::approval::ApprovalGateOutcome::Approved { .. })
        );
        if !allowed && let Some(dispatcher) = &self.tool_dispatcher {
            let taken = std::mem::take(&mut approval_scope.taken).answers;
            if !taken.is_empty() {
                let ids = taken.into_iter().map(|(id, _)| id).collect();
                dispatcher
                    .give_back_answers(ids, &self.question_context(execution))
                    .await;
            }
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    async fn ask_at_gate(
        &self,
        asking: tokio::sync::OwnedMutexGuard<()>,
        execution: &TurnExecutionContext,
        subject: QuestionSubject,
        tool_name: Option<String>,
        tool_arguments: Option<serde_json::Value>,
        hook_name: Option<String>,
        mut prompt: String,
        mut context: Option<serde_json::Value>,
        mut clock: swage_tool::question::QuestionClock,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
    ) -> Result<crate::approval::ApprovalGateOutcome, AgentError> {
        use crate::approval::ApprovalGateOutcome;
        use swage_storage::model::{ApprovalState, NewApprovalRequest};
        use swage_tool::question::QuestionError;

        if let Some(dispatcher) = &self.tool_dispatcher {
            let ctx = self.question_context(execution);
            let raised = tool_name.clone().zip(tool_arguments.clone());
            let also_opens = AlsoOpens::told_in(context.as_ref());
            let change_digest =
                swage_protocol::client::question::reviewed_change_digest(context.as_ref());
            if let Some(yes) = dispatcher
                .use_answer(&subject, raised.clone(), &also_opens, change_digest, &ctx)
                .await
            {
                approval_scope.taken.answers.push((yes.id, subject));
                return Ok(ApprovalGateOutcome::Approved {
                    scope: crate::approval::AnswerScope::Once,
                    login_marks: yes.login_marks,
                });
            }
            if self.config.approval_prompts_enabled
                && dispatcher
                    .question_waits(&subject, raised.as_ref(), change_digest, &ctx)
                    .await
            {
                return Ok(ApprovalGateOutcome::Waiting {
                    feedback: crate::approval::still_waiting_feedback(),
                });
            }
            // A hook words its own question.
            if hook_name.is_none() {
                prompt = dispatcher
                    .question_in_words(&subject, raised.as_ref(), prompt, &mut context, &ctx)
                    .await;
            }
            prompt = AlsoOpens::said_with(&also_opens, prompt);
            if !self.config.approval_prompts_enabled {
                let left = dispatcher
                    .leave_question(
                        swage_tool::question::ToolQuestion {
                            subject,
                            tool_name: tool_name.unwrap_or_default(),
                            arguments: tool_arguments.unwrap_or_default(),
                            prompt,
                            context,
                            timeout_secs: clock.timer.as_ref().map(|timer| timer.after.as_secs()),
                            timeout_policy: clock.timer.map(|timer| timer.policy),
                            hook_name,
                            under_way: None,
                            gone: None,
                        },
                        &ctx,
                    )
                    .await;
                return Ok(match left {
                    QuestionError::Waiting => ApprovalGateOutcome::Waiting {
                        feedback: crate::approval::still_waiting_feedback(),
                    },
                    QuestionError::Rejected => {
                        approval_scope.declined_by_person = true;
                        ApprovalGateOutcome::Rejected {
                            feedback: crate::approval::user_denied_feedback(),
                        }
                    }
                    QuestionError::Expired
                    | QuestionError::Gone
                    | QuestionError::Unavailable
                    | QuestionError::UnsupportedSubject => ApprovalGateOutcome::NobodyToAsk {
                        feedback: "This needs the user's yes, and they cannot be asked from \
                                   here. It did not run, no question is waiting, and the same \
                                   call would be refused again. Leave it undone, by any other \
                                   route too, and carry on with what does not depend on it. \
                                   Say in your reply what was left undone and that it needs \
                                   their yes, so that they can have it done from a \
                                   conversation of their own."
                            .into(),
                    },
                });
            }
        }
        use swage_tool::question::ClockChange;

        // A question with no timer waits until it is answered or the turn
        // is stopped. A timer too long to end on a date is no timer.
        let timeout_at = clock.deadline();
        let timeout_policy = clock
            .timer
            .as_ref()
            .map(|timer| timer.policy.clone())
            .unwrap_or_default();

        let mut offered = subject.offered_scopes(&self.question_place(execution));
        // An answer nothing would keep is not offered.
        if let (Some(dispatcher), Some(name), Some(arguments)) =
            (&self.tool_dispatcher, &tool_name, &tool_arguments)
            && dispatcher.asks_each_time(&subject, name, arguments)
        {
            offered.retain(swage_protocol::client::question::AnswerScope::is_once);
        }

        if cancel_token.is_cancelled() || approval_scope.is_closed() {
            return Ok(ApprovalGateOutcome::Interrupted);
        }

        // 1. Register the oneshot channel and transition the turn to
        // AwaitingApproval before the question is stored: whoever reads it
        // may answer at once, and an answer that finds nobody waiting
        // expires the question.
        let approval_id = Uuid::new_v4();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<crate::approval::ApprovalDecision>();
        let registration = self
            .approval_registrar
            .as_ref()
            .map(|registrar| registrar(approval_id, tx));
        self.storage
            .update_turn_state(execution.turn_id, TurnState::AwaitingApproval)
            .await?;

        // 2. Create the approval request record in storage.
        let approval = self
            .storage
            .create_approval_as(
                approval_id,
                NewApprovalRequest {
                    alternatives: subject.alternatives(),
                    owner: swage_protocol::client::question::QuestionOwner::Turn(execution.turn_id),
                    agent_id: self.config.agent_id.clone(),
                    subject: subject.clone(),
                    offered,
                    tool_name,
                    tool_arguments,
                    hook_name,
                    prompt,
                    context,
                    timeout_at,
                    timeout_policy: timeout_policy.clone(),
                    place: Some(self.question_place(execution)),
                },
            )
            .await?;

        // 3. Tell whoever registered the wait that the question is there.
        let Some(registration) = registration else {
            // No approval channel infrastructure — treat as rejection.
            let _ = self
                .storage
                .update_approval_state(
                    approval.id,
                    ApprovalState::Rejected,
                    Some("no approval channel configured"),
                )
                .await;
            let _ = self
                .storage
                .update_turn_state(execution.turn_id, TurnState::Processing)
                .await;
            return Ok(ApprovalGateOutcome::Rejected {
                feedback: "Tool requires approval but no approval channel is configured".into(),
            });
        };
        registration.asked();

        // 4. Emit ApprovalRequired.
        let _ = event_tx.send(AgentEvent::ApprovalRequired {
            approval_id: approval.id,
            turn_id: execution.turn_id,
            agent_id: self.config.agent_id.clone(),
            subject: approval.subject.clone(),
            alternatives: approval.alternatives.clone(),
            offered: approval.offered.clone(),
            tool_name: approval.tool_name.clone(),
            tool_arguments: approval.tool_arguments.clone(),
            hook_name: approval.hook_name.clone(),
            prompt: approval.prompt.clone(),
            context: approval.context.clone(),
            timeout_at: timeout_at.map(|at| at.to_rfc3339()),
            timeout_policy: timeout_policy.clone(),
        });

        // 5. Race the oneshot receiver against the clock and cancellation.
        // The human decision arrives, the timeout fires, what was asked about
        // goes away, or the turn is cooperatively cancelled (e.g. inter-agent
        // Cancel message).
        enum GateResult {
            Decision(crate::approval::ApprovalDecision),
            Timeout,
            Gone(&'static str),
            /// The sender was dropped with no decision. Where the question is
            /// still the turn's, the request was abandoned, as at a timeout.
            LetGo,
            Cancelled,
        }

        let gate_result = loop {
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break GateResult::Cancelled,
                () = approval_scope.reply_closed.cancelled() => break GateResult::Gone("the provider ended the reply before the question was answered"),
                result = &mut rx => break match result {
                    Ok(d) => GateResult::Decision(d),
                    Err(_) => GateResult::LetGo,
                },
                change = clock.change() => match change {
                    ClockChange::RanOut => break GateResult::Timeout,
                    ClockChange::Gone(why) => break GateResult::Gone(why),
                    ClockChange::Stopped | ClockChange::Running => {}
                },
            }
            // An answer is weighed against the stored deadline too.
            if let Err(error) = self
                .storage
                .set_approval_deadline(approval.id, clock.deadline())
                .await
            {
                tracing::warn!(approval_id = %approval.id, %error, "could not move a question's deadline");
            }
        };

        // A question left to the session is no longer the turn's, answered
        // since or not: whatever is said to it is given to the session, and
        // the turn goes on without the answer. A turn-only question closed
        // because the person sent another message also lets the turn go on
        // without the answer.
        if matches!(gate_result, GateResult::Timeout | GateResult::LetGo)
            && let Some(record) = self.storage.get_approval(approval.id).await?
        {
            if record.owner.turn_id().is_none() {
                self.storage
                    .update_turn_state(execution.turn_id, TurnState::Processing)
                    .await?;
                return Ok(ApprovalGateOutcome::Waiting {
                    feedback: crate::approval::still_waiting_feedback(),
                });
            }
            if record.state == ApprovalState::Expired
                && record.decision_reason.as_deref() == Some(crate::approval::SUPERSEDED_BY_MESSAGE)
            {
                self.storage
                    .update_turn_state(execution.turn_id, TurnState::Processing)
                    .await?;
                return Ok(ApprovalGateOutcome::Expired {
                    gone: false,
                    feedback: "The person sent another message before answering this question, \
                               so it was not done."
                        .into(),
                });
            }
        }
        // Expiry competes with the durable decision, not merely delivery on
        // the channel. A client may commit its answer before its sender is
        // polled again; that committed answer owns the gate. A dropped sender
        // has nothing more to deliver, and its receiver cannot be read twice.
        let delivers = !matches!(gate_result, GateResult::LetGo);
        let unanswered = match gate_result {
            GateResult::LetGo => Some("approval wait ended before a decision"),
            GateResult::Timeout => Some("approval timed out"),
            GateResult::Gone(why) => Some(why),
            GateResult::Decision(_) | GateResult::Cancelled => None,
        };
        let gate_result = if let Some(why) = unanswered
            && !self
                .storage
                .update_approval_state(approval.id, ApprovalState::Expired, Some(why))
                .await?
        {
            match self.storage.get_approval(approval.id).await? {
                Some(record)
                    if matches!(
                        record.state,
                        ApprovalState::Approved | ApprovalState::Rejected
                    ) =>
                {
                    let recorded = crate::approval::ApprovalDecision {
                        alternative: None,
                        decision: if record.state == ApprovalState::Approved {
                            crate::approval::ApprovalDecisionValue::Approved
                        } else {
                            crate::approval::ApprovalDecisionValue::Rejected
                        },
                        // A lost delivery cannot establish a retained grant.
                        scope: crate::approval::AnswerScope::Once,
                        reason: record.decision_reason,
                    };
                    tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => GateResult::Cancelled,
                        decision = &mut rx, if delivers => {
                            GateResult::Decision(decision.unwrap_or(recorded))
                        }
                        () = std::future::ready(()), if !delivers => {
                            GateResult::Decision(recorded)
                        }
                    }
                }
                // Left to the session as its time ran out here.
                Some(record) if record.owner.turn_id().is_none() => {
                    self.storage
                        .update_turn_state(execution.turn_id, TurnState::Processing)
                        .await?;
                    return Ok(ApprovalGateOutcome::Waiting {
                        feedback: crate::approval::still_waiting_feedback(),
                    });
                }
                // The gateway can record a timeout before dropping the
                // sender. A withdrawn target still has its own reason.
                _ if matches!(gate_result, GateResult::Gone(_)) => gate_result,
                _ => GateResult::Timeout,
            }
        } else {
            gate_result
        };

        match gate_result {
            GateResult::Cancelled => {
                // Cooperative cancellation — interrupt this gate regardless of
                // timeout policy without closing the shared scope, since a
                // hosted turn can withdraw one call while continuing others.
                // Turn-level stops already close the round's cancellation and
                // withdrawal tokens.
                approval_scope.interrupted = Some((approval.id, asking));
                self.interrupt_approval_gate(
                    approval.id,
                    crate::approval::WORK_STOPPED_REASON,
                    true,
                )
                .await
            }
            GateResult::Decision(d) if d.is_approved() => {
                if !self
                    .resume_after_approval_decision(
                        approval.id,
                        execution.turn_id,
                        ApprovalState::Approved,
                        d.reason.as_deref(),
                    )
                    .await?
                {
                    return Ok(ApprovalGateOutcome::Interrupted);
                }
                if !d.scope.is_once()
                    && approval.subject == subject
                    && let Some(selected) =
                        d.selected_subject(&approval.subject, &approval.alternatives)
                {
                    approval_scope.remember(selected.clone());
                }
                let _ = event_tx.send(AgentEvent::ApprovalConfirmed {
                    approval_id: approval.id,
                    decision: crate::approval::ApprovalDecisionValue::Approved,
                    reason: d.reason,
                });
                Ok(ApprovalGateOutcome::Approved {
                    scope: d.scope,
                    login_marks: registration.login_marks.get().copied(),
                })
            }
            GateResult::Decision(d) => {
                // Rejected by human.
                let reason_text = d
                    .reason
                    .clone()
                    .unwrap_or_else(|| "rejected by reviewer".into());
                let feedback = crate::approval::user_denied_feedback();
                if !self
                    .resume_after_approval_decision(
                        approval.id,
                        execution.turn_id,
                        ApprovalState::Rejected,
                        d.reason.as_deref(),
                    )
                    .await?
                {
                    return Ok(ApprovalGateOutcome::Interrupted);
                }
                approval_scope.declined_by_person = true;
                let _ = event_tx.send(AgentEvent::ApprovalConfirmed {
                    approval_id: approval.id,
                    decision: crate::approval::ApprovalDecisionValue::Rejected,
                    reason: d.reason,
                });
                tracing::info!(
                    approval_id = %approval.id,
                    turn_id = %execution.turn_id,
                    reason = %reason_text,
                    "tool approval rejected and settled"
                );
                Ok(ApprovalGateOutcome::Rejected { feedback })
            }
            GateResult::Gone(why) => {
                // No limit was reached, so the timeout's policy has no say:
                // the turn goes on.
                let _ = event_tx.send(AgentEvent::ApprovalExpired {
                    approval_id: approval.id,
                    timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
                });
                if !self
                    .resume_after_approval_decision(
                        approval.id,
                        execution.turn_id,
                        ApprovalState::Expired,
                        Some(why),
                    )
                    .await?
                {
                    return Ok(ApprovalGateOutcome::Interrupted);
                }
                if approval_scope.reply_closed() {
                    return Ok(ApprovalGateOutcome::Interrupted);
                }
                Ok(ApprovalGateOutcome::Expired {
                    feedback: format!("Tool call rejected: {why}"),
                    gone: true,
                })
            }
            GateResult::Timeout | GateResult::LetGo => {
                // Timeout or channel dropped — apply policy.
                let _ = event_tx.send(AgentEvent::ApprovalExpired {
                    approval_id: approval.id,
                    timeout_policy: timeout_policy.clone(),
                });
                let reason = match gate_result {
                    GateResult::LetGo => "approval wait ended before a decision",
                    _ => "approval timed out",
                };
                let feedback = match gate_result {
                    GateResult::LetGo => {
                        "Tool call did not run: approval wait ended before a decision"
                    }
                    _ => "Tool call rejected: approval timed out",
                };

                match timeout_policy {
                    swage_core::ApprovalTimeoutPolicy::Reject => {
                        // Treat timeout as rejection — turn continues.
                        if !self
                            .resume_after_approval_decision(
                                approval.id,
                                execution.turn_id,
                                ApprovalState::Expired,
                                Some(reason),
                            )
                            .await?
                        {
                            return Ok(ApprovalGateOutcome::Interrupted);
                        }
                        Ok(ApprovalGateOutcome::Expired {
                            feedback: feedback.into(),
                            gone: false,
                        })
                    }
                    swage_core::ApprovalTimeoutPolicy::Interrupt => {
                        // Turn is interrupted — close the question slot before
                        // `asking` drops so no sibling call can open another.
                        let _ = approval_scope.call_interruption.set(reason.to_owned());
                        approval_scope.close();
                        self.interrupt_approval_gate(approval.id, reason, false)
                            .await
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Message processing and session management
// ---------------------------------------------------------------------------

impl Agent {
    /// Process a user message through the single-turn execution path.
    ///
    /// Resolves the target thread, creates a turn, persists the user message,
    /// runs BeforeInbound hooks, calls the LLM, runs AfterResponse hooks,
    /// scans for leaked credentials, persists the assistant response, and
    /// returns an [`OutboundMessage`] with token counts.
    ///
    /// Mark turn as Failed and thread as Idle — used on error recovery paths.
    /// Why it failed is recorded first, so no reader finds the turn failed
    /// without why: in the embedder's words for `failure`, the event that
    /// tells it of the failure, or else as `explanation`.
    async fn fail_turn_and_idle(
        &self,
        turn_id: Uuid,
        thread_id: Uuid,
        explanation: &str,
        failure: &AgentEvent,
    ) {
        let ending = crate::failure_explanation::failed_ending(
            self.failure_explanation.as_deref(),
            explanation,
            failure,
        );
        if let Err(error) = self
            .storage
            .end_turn(thread_id, turn_id, None, Vec::new(), ending)
            .await
        {
            tracing::warn!(%turn_id, %error, "failed to mark the turn failed with its reason");
        }
    }

    // -----------------------------------------------------------------------
    // Hook dispatch helpers
    // -----------------------------------------------------------------------

    /// Dispatch an `AfterResponse` hook, returning the (possibly modified) content.
    ///
    /// When no hook registry is configured, the content passes through unchanged.
    /// A blocking hook produces `AgentError::HookBlocked`.
    pub(crate) async fn dispatch_after_response(
        &self,
        content: &str,
    ) -> Result<String, AgentError> {
        let registry = match &self.hook_registry {
            Some(r) => r,
            None => return Ok(content.to_owned()),
        };

        let event = HookEvent::AfterResponse {
            content: content.to_owned(),
        };

        match registry.dispatch(event).await {
            HookOutcome::Continue => Ok(content.to_owned()),
            HookOutcome::ContinueModified(modified) => {
                if let HookEvent::AfterResponse {
                    content: new_content,
                } = *modified
                {
                    Ok(new_content)
                } else {
                    Ok(content.to_owned())
                }
            }
            HookOutcome::Block(reason) => Err(AgentError::HookBlocked {
                hook: "AfterResponse".into(),
                reason,
            }),
            // RequestApproval is only meaningful on PreToolUse hooks.
            // Silently continue for hook contexts where approval has no effect.
            HookOutcome::RequestApproval { .. } => {
                tracing::warn!(
                    "RequestApproval returned from AfterResponse hook — not applicable; continuing"
                );
                Ok(content.to_owned())
            }
        }
    }

    // -----------------------------------------------------------------------
    // Leak detection
    // -----------------------------------------------------------------------

    fn required_step_error(&self) -> Option<AgentError> {
        self.required_step_failure
            .as_ref()
            .and_then(|reason| reason.get())
            .map(|reason| AgentError::RequiredStepFailed(reason.clone()))
    }

    async fn check_required_step(
        &self,
        execution: &TurnExecutionContext,
        text: &str,
        reply_events: &mut ReplyEvents<'_>,
    ) -> Result<(), AgentError> {
        let Some(error) = self.required_step_error() else {
            return Ok(());
        };
        self.fail_reply(execution, text, reply_events, &error).await;
        Err(error)
    }

    async fn fail_reply(
        &self,
        execution: &TurnExecutionContext,
        text: &str,
        reply_events: &mut ReplyEvents<'_>,
        error: &AgentError,
    ) {
        let message = error.to_string();
        self.record_failed_reply(
            execution,
            text,
            error
                .key_failure(
                    self.config
                        .model_id
                        .as_deref()
                        .unwrap_or_else(|| self.provider.model_id()),
                    self.provider.configured_provider_id(),
                )
                .map(AgentEvent::ProviderFailure)
                .unwrap_or_else(|| AgentEvent::Error {
                    message: message.clone(),
                    provider_failure: false,
                }),
            &message,
            reply_events,
        )
        .await;
    }

    /// Keep the partial reply when a turn fails.
    async fn record_failed_reply(
        &self,
        execution: &TurnExecutionContext,
        text: &str,
        failure: AgentEvent,
        explanation: &str,
        reply_events: &mut ReplyEvents<'_>,
    ) {
        let reply = self.terminal_reply(execution, text).await;
        let ending = crate::failure_explanation::failed_ending(
            self.failure_explanation.as_deref(),
            explanation,
            &failure,
        );
        self.end_turn_with_reply(
            execution.thread_id,
            execution.turn_id,
            reply,
            Vec::new(),
            ending,
            reply_events,
        )
        .await;
        let _ = reply_events.sender.send(failure);
    }

    /// The reply a turn ending short keeps: its text, or an empty reply
    /// that owns the calls a tool-only turn recorded.
    async fn terminal_reply(
        &self,
        execution: &TurnExecutionContext,
        text: &str,
    ) -> Option<swage_storage::model::AppendMessage> {
        let content = self.scan_output(text);
        if content.is_empty()
            && self
                .storage
                .list_tool_calls_by_turn(execution.turn_id)
                .await
                .is_ok_and(|calls| calls.is_empty())
        {
            return None;
        }
        Some(self.assistant_reply(execution.thread_id, execution.turn_id, content))
    }

    fn assistant_reply(
        &self,
        thread_id: Uuid,
        turn_id: Uuid,
        content: String,
    ) -> swage_storage::model::AppendMessage {
        swage_storage::model::AppendMessage {
            client_id: None,
            thread_id,
            attachments: Vec::new(),
            turn_id: Some(turn_id),
            role: Role::Assistant,
            origin: swage_storage::MessageOrigin::Assistant,
            delivered: false,
            content,
            agent_id: self.config.agent_id.clone(),
        }
    }

    /// End a turn cut short of its reply: the `reply` it keeps, the calls
    /// it started (those in `calls` with the result each was given), its
    /// `ending` and its thread's state go into the record in one
    /// write, so nothing reads the turn as ended without them. A write that
    /// fails leaves the turn open for start-up recovery and says the record
    /// is incomplete. Returns the state the turn ended in, or `None` where
    /// the write failed.
    async fn end_turn_with_reply(
        &self,
        thread_id: Uuid,
        turn_id: Uuid,
        reply: Option<swage_storage::model::AppendMessage>,
        calls: Vec<swage_storage::model::ToolCallSettlement>,
        ending: swage_storage::model::TurnEnding,
        reply_events: &mut ReplyEvents<'_>,
    ) -> Option<TurnState> {
        match self
            .storage
            .end_turn(thread_id, turn_id, reply, calls, ending)
            .await
        {
            Ok(ended) => Some(ended),
            Err(error) => {
                tracing::error!(%turn_id, %error, "a turn's ending could not be recorded");
                let _ = reply_events.sender.send(AgentEvent::RecordIntegrityLost {
                    turn_id,
                    reason: format!("the turn's ending could not be recorded: {error}"),
                });
                None
            }
        }
    }

    /// Keep readable reasoning captured during a round that ends early so a
    /// reload shows it alongside the partial reply. Native replay records are
    /// omitted so an unfinished round is never replayed to a provider.
    async fn persist_terminal_reasoning(
        &self,
        turn_id: Uuid,
        round: usize,
        text: &str,
        reply_events: &mut ReplyEvents<'_>,
        passages: &mut Vec<swage_storage::model::ReasoningPassage>,
    ) -> Result<(), swage_core::StorageError> {
        if passages.is_empty() {
            return Ok(());
        }
        self.record_round_reply(
            turn_id,
            round,
            text,
            reply_events,
            std::mem::take(passages),
            Vec::new(),
        )
        .await
    }

    /// Keep what a provider round wrote: its text, its reasoning, and the
    /// text shown since the last round kept, masked as the turn's reply is so
    /// that the two can be read against each other. Each passage of reasoning
    /// keeps its place in that text.
    async fn record_round_reply(
        &self,
        turn_id: Uuid,
        round: usize,
        text: &str,
        reply_events: &mut ReplyEvents<'_>,
        mut passages: Vec<swage_storage::model::ReasoningPassage>,
        native_reasoning: Vec<swage_core::NativeReasoning>,
    ) -> Result<(), swage_core::StorageError> {
        let shown = std::mem::take(&mut reply_events.shown_since_record);
        let masked = self.scan_reply(&shown);
        for passage in &mut passages {
            passage.after_bytes =
                place_once_masked(&shown, &masked, passage.after_bytes, &|text| {
                    self.scan_reply(text)
                });
        }
        self.storage
            .record_provider_round_reply(
                turn_id,
                round as i64,
                text.to_owned(),
                Some(masked),
                passages,
                native_reasoning,
            )
            .await
    }

    async fn persist_terminal_reasoning_best_effort(
        &self,
        turn_id: Uuid,
        round: usize,
        text: &str,
        reply_events: &mut ReplyEvents<'_>,
        passages: &mut Vec<swage_storage::model::ReasoningPassage>,
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    ) {
        if let Err(error) = self
            .persist_terminal_reasoning(turn_id, round, text, reply_events, passages)
            .await
        {
            tracing::error!(%turn_id, %error, "streamed reasoning could not be persisted");
            let _ = event_tx.send(AgentEvent::RecordIntegrityLost {
                turn_id,
                reason: format!("streamed reasoning could not be persisted: {error}"),
            });
        }
    }

    /// Preserve terminal response text and the assistant row that owns recorded
    /// tool effects in conversation projections, including tool-only turns.
    async fn persist_terminal_response(
        &self,
        execution: &TurnExecutionContext,
        text: &str,
    ) -> Result<(), AgentError> {
        let safe_content = self.scan_output(text);
        if safe_content.is_empty()
            && self
                .storage
                .list_tool_calls_by_turn(execution.turn_id)
                .await?
                .is_empty()
        {
            return Ok(());
        }
        self.storage
            .append_message(swage_storage::model::AppendMessage {
                client_id: None,
                thread_id: execution.thread_id,
                attachments: Vec::new(),
                turn_id: Some(execution.turn_id),
                role: Role::Assistant,
                origin: swage_storage::MessageOrigin::Assistant,
                delivered: false,
                content: safe_content.clone(),
                agent_id: self.config.agent_id.clone(),
            })
            .await?;
        self.storage
            .update_response(execution.turn_id, &safe_content)
            .await?;
        Ok(())
    }

    /// End a stopped turn with its partial reply in one write
    /// (`end_turn_with_reply`): cancelled by a person's Stop, or interrupted
    /// with the embedder's reason when it is stopping every turn at once.
    async fn settle_stopped_turn(
        &self,
        thread_id: Uuid,
        turn_id: Uuid,
        partial: &str,
        reply_events: &mut ReplyEvents<'_>,
    ) -> AgentError {
        self.settle_stopped_turn_with_calls(thread_id, turn_id, partial, Vec::new(), reply_events)
            .await;
        AgentError::Cancelled
    }

    async fn settle_stopped_turn_with_calls(
        &self,
        thread_id: Uuid,
        turn_id: Uuid,
        partial: &str,
        calls: Vec<swage_storage::model::ToolCallSettlement>,
        reply_events: &mut ReplyEvents<'_>,
    ) -> Option<TurnState> {
        let reply = (!partial.is_empty())
            .then(|| self.assistant_reply(thread_id, turn_id, self.scan_output(partial)));
        let ending = if self
            .restart_completing_turn
            .as_ref()
            .and_then(|id| id.get())
            == Some(&turn_id)
        {
            swage_storage::model::TurnEnding::Completed
        } else {
            match self.interruption.as_ref().and_then(|reason| reason.get()) {
                Some(reason) => swage_storage::model::TurnEnding::ShutDown(reason.clone()),
                None => swage_storage::model::TurnEnding::Cancelled,
            }
        };
        self.end_turn_with_reply(thread_id, turn_id, reply, calls, ending, reply_events)
            .await
    }

    /// The reply `text` as the record keeps it.
    fn scan_reply(&self, text: &str) -> String {
        if self.config.output_schema.is_some() {
            self.scan_schema_reply(text)
        } else {
            self.scan_output(text)
        }
    }

    fn scan_schema_reply(&self, text: &str) -> String {
        let values = self.storage.registered_secret_values().current();
        self.scan_output(&mask_reply_secrets(text, &values))
    }

    /// Mask registered secret values before scanning for credential patterns.
    /// If scanning is disabled or panics, return the text with registered
    /// values masked.
    pub(crate) fn scan_output(&self, text: &str) -> String {
        let mut text = text.to_owned();
        self.storage.registered_secret_values().mask(&mut text);
        let detector = match &self.leak_detector {
            Some(d) => d.clone(),
            None => return text,
        };

        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| detector.scan(&text))) {
            Ok(redacted) => redacted,
            Err(_) => {
                tracing::warn!(
                    "leak detector panicked during scan — returning registered-secret-masked text"
                );
                text
            }
        }
    }
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod judge_seam_tests {
    //! An unattended turn's request beyond its grants goes to the judge and
    //! fails closed without a yes; a granted call still runs unreviewed.
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use swage_core::ToolError;
    use swage_safety::LeakDetector;
    use swage_storage::model::{NewSession, NewThread, NewTurn};
    use swage_storage::store::{AuditStore, SessionStore, ThreadStore, TopicStore, TurnStore};
    use swage_storage::{SqliteStorage, Storage, TurnState};
    use swage_tool::context::ToolContext;
    use swage_tool::tool::Tool;

    use super::*;
    use crate::judge::{
        JudgeRequest, JudgeVerdict, Judgement, RequestJudge, RequestedReach, SharedRequestJudge,
    };

    const OUTSIDE: &str = "/srv/notes/plan.md";

    /// Reads a path only once the context grants it; otherwise asks for the
    /// location, as the native file tools do.
    struct OutsideReadTool;

    #[async_trait]
    impl Tool for OutsideReadTool {
        fn name(&self) -> &str {
            "outside_read"
        }
        fn description(&self) -> &str {
            "reads a file (test double)"
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object", "properties": { "path": { "type": "string" }, "justification": { "type": "string" } }, "required": ["path"] })
        }
        async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            let path = params["path"].as_str().unwrap_or_default().to_owned();
            if ctx
                .allowed_paths()
                .iter()
                .any(|granted| granted.to_str() == Some(path.as_str()))
            {
                Ok(json!({ "read": path }))
            } else {
                Err(ToolError::from(swage_core::LocationRequest {
                    name: "outside_read".into(),
                    path,
                    access: LocationAccess::Read,
                    holds: None,
                    within_private: None,
                    timeout_secs: None,
                    timeout_policy: None,
                }))
            }
        }
    }

    struct CountedOutsideRead {
        executions: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountedOutsideRead {
        fn name(&self) -> &str {
            OutsideReadTool.name()
        }
        fn description(&self) -> &str {
            OutsideReadTool.description()
        }
        fn parameters(&self) -> Value {
            OutsideReadTool.parameters()
        }
        async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            let result = OutsideReadTool.execute(params, ctx).await;
            if result.is_ok() {
                self.executions.fetch_add(1, Ordering::SeqCst);
            }
            result
        }
    }

    fn observe_outside_reads(agent: &mut Agent) -> Arc<AtomicUsize> {
        let executions = Arc::new(AtomicUsize::new(0));
        agent.tool_dispatcher = Some(ToolDispatcher::allow_all(vec![
            Arc::new(CountedOutsideRead {
                executions: executions.clone(),
            }) as Arc<dyn Tool>,
        ]));
        executions
    }

    /// Answers every request with the scripted judgement and keeps what it
    /// was asked.
    struct ScriptedJudge {
        judgement: Judgement,
        asked: Mutex<Vec<JudgeRequest>>,
    }

    #[async_trait]
    impl RequestJudge for ScriptedJudge {
        async fn judge(&self, request: JudgeRequest) -> Judgement {
            self.asked.lock().expect("asked").push(request);
            self.judgement.clone()
        }
    }

    /// A judge the operator has not switched on, as the gateway's is by
    /// default.
    struct SwitchedOffJudge;

    #[async_trait]
    impl RequestJudge for SwitchedOffJudge {
        async fn judge(&self, _: JudgeRequest) -> Judgement {
            panic!("a judge that is switched off is never asked");
        }

        fn is_configured(&self) -> bool {
            false
        }
    }

    fn scripted(verdict: JudgeVerdict, reason: &str) -> Arc<ScriptedJudge> {
        Arc::new(ScriptedJudge {
            judgement: Judgement {
                verdict,
                confident: true,
                reason: reason.into(),
                judge: Some("judge".into()),
            },
            asked: Mutex::new(Vec::new()),
        })
    }

    fn outside_read_dispatcher() -> ToolDispatcher {
        let mut registry = swage_tool::registry::ToolRegistry::new();
        registry
            .register(Arc::new(OutsideReadTool))
            .expect("registration should succeed");
        ToolDispatcher::new(
            Arc::new(registry),
            swage_tool::permission::PermissionConfig {
                allow: vec!["*".into()],
                deny: vec![],
                bundles: std::collections::HashMap::new(),
                require_approval: vec![],
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
    }

    /// An unattended agent (prompts disabled, permissions not bypassed) over
    /// in-memory storage, judged by `judge` when one is given.
    async fn unattended_fixture(
        judge: Option<SharedRequestJudge>,
    ) -> (Agent, TurnExecutionContext, Arc<SqliteStorage>) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("in-memory storage"));
        let topic = storage.general_scope().await.expect("default topic");
        let session = storage
            .create_session(NewSession {
                agent_id: "agent".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .expect("session");
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "agent".into(),
            },
        )
        .await
        .expect("thread");
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent".into(),
                state: TurnState::Pending,
                user_input: Some("read the plan".into()),
                parent_turn_id: None,
            })
            .await
            .expect("turn");
        let mut config = AgentConfig::new("agent").with_workspace("/work", vec!["/work".into()]);
        config.approval_prompts_enabled = false;
        let agent = Agent {
            config: Arc::new(config),
            provider: Arc::new(swage_provider::UnsupportedLlmProvider::new("not called")),
            storage: Arc::clone(&storage) as Arc<dyn Storage>,
            tool_dispatcher: Some(outside_read_dispatcher()),
            hook_registry: None,
            leak_detector: None,
            approval_registrar: None,
            request_judge: judge,
            request_inputs: Vec::new(),
            model_call_steps: None,
            required_step_failure: None,
            interruption: None,
            restart_completing_turn: None,
            delegation_handler: None,
            context_transfer_config: swage_config::ContextTransferConfig::default(),
            compaction_summariser: None,
            standing_changes: None,
            failure_explanation: None,
        };
        let execution = TurnExecutionContext {
            session_id: session.id,
            thread_id: thread.id,
            turn_id: turn.id,
            topic_id: Some(topic.id),
        };
        (agent, execution, storage)
    }

    /// A yes kept for the turn lets a call through only while it stands: one
    /// the person has taken back since is no yes to the next.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_yes_taken_back_during_the_turn_lets_no_further_call_through() {
        struct Remembers(Vec<QuestionSubject>);

        #[async_trait]
        impl swage_tool::dispatch::ToolExecutionStrategy for Remembers {
            async fn answers_in_force(&self) -> Option<Vec<QuestionSubject>> {
                Some(self.0.clone())
            }
            async fn execute(
                &self,
                tool: &dyn Tool,
                _tool_name: &str,
                params: &Value,
                ctx: &dyn ToolContext,
            ) -> Result<Value, ToolError> {
                tool.execute(params.clone(), ctx).await
            }
        }

        let plan = QuestionSubject::Location {
            path: "/elsewhere/plan".into(),
            access: LocationAccess::Read,
        };
        for (stands, passes) in [(vec![plan.clone()], true), (Vec::new(), false)] {
            let (mut agent, execution, _storage) = unattended_fixture(None).await;
            let dispatcher = agent.tool_dispatcher.take().unwrap();
            agent.tool_dispatcher =
                Some(dispatcher.with_execution_strategy(Arc::new(Remembers(stands))));
            let mut scope = TurnApprovalScope::default();
            scope.mark_unattended();
            scope.remember(plan.clone());
            let call = ToolCall {
                call_id: "call-1".into(),
                name: "outside_read".into(),
                arguments: json!({ "path": "/elsewhere/plan" }),
            };
            let settled = agent
                .run_tool_call(
                    &call,
                    0,
                    0,
                    &execution,
                    &[],
                    &tokio::sync::mpsc::unbounded_channel().0,
                    &tokio_util::sync::CancellationToken::new(),
                    &mut scope,
                    &mut tool_call::CallEnding::default(),
                )
                .await
                .unwrap();
            assert_eq!(!settled.is_error, passes, "{}", settled.content);
        }
    }

    async fn dispatch_outside_read(
        agent: &Agent,
        execution: &TurnExecutionContext,
    ) -> ToolDispatchResult {
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        scope.mark_unattended();
        agent
            .dispatch_tool_call(
                &ToolCall {
                    call_id: "call-1".into(),
                    name: "outside_read".into(),
                    arguments: json!({ "path": OUTSIDE, "justification": "the plan the task is about" }),
                },
                execution,
                &[],
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &swage_tool::admission::Admission::default(),
            )
            .await
            .expect("dispatch settles")
    }

    async fn recorded_judgements(
        storage: &SqliteStorage,
        execution: &TurnExecutionContext,
    ) -> Vec<swage_storage::AuditEvent> {
        storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                session_id: Some(execution.session_id),
                event_kind: Some("request_judged".into()),
                ..Default::default()
            })
            .await
            .expect("audit read")
    }

    async fn recorded_judgement(
        storage: &SqliteStorage,
        execution: &TurnExecutionContext,
    ) -> Value {
        let events = recorded_judgements(storage, execution).await;
        assert_eq!(
            events.len(),
            1,
            "exactly one judgement is recorded: {events:?}"
        );
        assert_eq!(events[0].entity_kind, "turn");
        assert_eq!(events[0].entity_id, execution.turn_id.to_string());
        events[0].metadata.clone()
    }

    /// Changes a file in each of two places outside the workspace, asking
    /// for whichever its context does not yet grant, as the file tools do.
    struct TwoPlaceWrite;

    const FIRST_PLACE: &str = "/srv/one";
    const SECOND_PLACE: &str = "/srv/two";

    #[async_trait]
    impl Tool for TwoPlaceWrite {
        fn name(&self) -> &str {
            "two_place_write"
        }
        fn description(&self) -> &str {
            "writes in two places (test double)"
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object", "properties": {} })
        }
        async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            for place in [FIRST_PLACE, SECOND_PLACE] {
                if !ctx
                    .allowed_paths()
                    .iter()
                    .any(|granted| std::path::Path::new(place).starts_with(granted))
                {
                    return Err(ToolError::from(swage_core::LocationRequest {
                        name: "two_place_write".into(),
                        path: place.into(),
                        access: LocationAccess::Write,
                        holds: None,
                        within_private: None,
                        timeout_secs: None,
                        timeout_policy: None,
                    }));
                }
            }
            Ok(json!({ "written": [FIRST_PLACE, SECOND_PLACE] }))
        }
    }

    async fn dispatch_two_place_write(
        agent: &mut Agent,
        execution: &TurnExecutionContext,
        mut scope: TurnApprovalScope,
    ) -> ToolDispatchResult {
        agent.tool_dispatcher = Some(ToolDispatcher::allow_all(vec![
            Arc::new(TwoPlaceWrite) as Arc<dyn Tool>
        ]));
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        agent
            .dispatch_tool_call(
                &ToolCall {
                    call_id: "call-1".into(),
                    name: "two_place_write".into(),
                    arguments: json!({ "justification": "the edit spans both" }),
                },
                execution,
                &[],
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &swage_tool::admission::Admission::default(),
            )
            .await
            .expect("dispatch settles")
    }

    /// A call that needs a second location once the first is allowed is
    /// asked about the second in turn, and runs once both are allowed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_reaching_two_locations_is_decided_for_each() {
        let judge = scripted(JudgeVerdict::Allowed, "both are the task's");
        let (mut agent, execution, storage) =
            unattended_fixture(Some(judge.clone() as SharedRequestJudge)).await;
        let mut scope = TurnApprovalScope::default();
        scope.mark_unattended();
        let result = dispatch_two_place_write(&mut agent, &execution, scope).await;
        assert!(!result.is_error, "{}", result.content);
        let asked: Vec<String> = judge
            .asked
            .lock()
            .expect("asked")
            .iter()
            .map(|request| format!("{:?}", request.reach))
            .collect();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[0].contains(FIRST_PLACE) && asked[1].contains(SECOND_PLACE));
        assert_eq!(recorded_judgements(&storage, &execution).await.len(), 2);

        // A session that asks nothing reaches both, and records each.
        let (mut agent, execution, storage) = unattended_fixture(None).await;
        let scope = TurnApprovalScope::for_choice(
            Vec::new(),
            swage_protocol::client::permission::PermissionPreset::Unrestricted.into(),
            false,
            false,
        );
        let result = dispatch_two_place_write(&mut agent, &execution, scope).await;
        assert!(!result.is_error, "{}", result.content);
        let reached = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                session_id: Some(execution.session_id),
                event_kind: Some("resource_decided".into()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        assert_eq!(reached.len(), 2, "{reached:?}");
    }

    /// Asks the person about the subject its call names.
    struct AsksThePerson;

    #[async_trait]
    impl Tool for AsksThePerson {
        fn name(&self) -> &str {
            "asks_the_person"
        }
        fn description(&self) -> &str {
            "asks the person (test double)"
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object", "properties": {} })
        }
        async fn execute(&self, asked: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            ctx.ask(swage_tool::question::ToolQuestion {
                subject: serde_json::from_value(asked.clone()).expect("a question's subject"),
                tool_name: self.name().into(),
                arguments: asked,
                prompt: "Will you?".into(),
                context: None,
                timeout_secs: None,
                timeout_policy: None,
                hook_name: None,
                under_way: None,
                gone: None,
            })
            .await?;
            Ok(json!({ "answered": true }))
        }
    }

    /// A step only the person can take is asked of them in every session
    /// they attend. One that asks for no permission still asks for none, and
    /// where nobody attends nobody is asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_only_the_person_can_take_is_asked_of_them_whatever_the_session_may_do() {
        use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};
        for (preset, ask_before_changes, skip_permissions, asks_permission) in [
            (PermissionPreset::Workspace, true, false, true),
            (PermissionPreset::Workspace, false, false, true),
            (PermissionPreset::Workspace, false, true, false),
            (PermissionPreset::Unrestricted, false, false, false),
        ] {
            let choice = PermissionChoice {
                preset,
                ask_before_changes,
            };
            for attended in [true, false] {
                let (mut agent, execution, _storage) = unattended_fixture(None).await;
                Arc::make_mut(&mut agent.config).approval_prompts_enabled = attended;
                agent.tool_dispatcher = Some(ToolDispatcher::allow_all(vec![
                    Arc::new(AsksThePerson) as Arc<dyn Tool>,
                ]));
                agent.approval_registrar = Some(Arc::new(|_, sender| {
                    sender
                        .send(crate::approval::ApprovalDecision {
                            alternative: None,
                            decision: crate::approval::ApprovalDecisionValue::Approved,
                            scope: crate::approval::AnswerScope::Once,
                            reason: None,
                        })
                        .unwrap();
                    crate::approval::ApprovalChannelRegistration::default()
                }));
                for (subject, expected) in [
                    (
                        QuestionSubject::SignIn {
                            site: "example.org".into(),
                            session_id: execution.session_id,
                        },
                        attended,
                    ),
                    (
                        QuestionSubject::Site {
                            host: "example.org".into(),
                        },
                        attended && asks_permission,
                    ),
                ] {
                    let case =
                        format!("{choice:?}, skipping {skip_permissions}, {attended}: {subject:?}");
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let mut scope = TurnApprovalScope::for_choice(
                        Vec::new(),
                        choice,
                        skip_permissions,
                        attended,
                    );
                    let result = agent
                        .dispatch_tool_call(
                            &ToolCall {
                                call_id: "ask".into(),
                                name: "asks_the_person".into(),
                                arguments: serde_json::to_value(&subject).expect("subject"),
                            },
                            &execution,
                            &[],
                            &tx,
                            &tokio_util::sync::CancellationToken::new(),
                            &mut scope,
                            None,
                            &swage_tool::admission::Admission::default(),
                        )
                        .await
                        .expect("dispatch settles");
                    let mut asked = false;
                    while let Ok(event) = rx.try_recv() {
                        asked |= matches!(event, AgentEvent::ApprovalRequired { .. });
                    }
                    assert_eq!(asked, expected, "{case}: {}", result.content);
                    assert_eq!(!result.is_error, expected, "{case}: {}", result.content);
                }
            }
        }
    }

    /// A no to a question a running tool asks is recorded as the person's and
    /// told as theirs. Where nobody could be asked, nobody said no.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_persons_no_to_a_running_tool_is_told_as_theirs() {
        for somebody_to_ask in [true, false] {
            let (mut agent, execution, _storage) = unattended_fixture(None).await;
            Arc::make_mut(&mut agent.config).approval_prompts_enabled = true;
            agent.tool_dispatcher = Some(ToolDispatcher::allow_all(vec![
                Arc::new(AsksThePerson) as Arc<dyn Tool>
            ]));
            agent.approval_registrar = somebody_to_ask.then(|| {
                let says_no: crate::approval::ApprovalChannelRegistrar = Arc::new(|_, sender| {
                    sender
                        .send(crate::approval::ApprovalDecision {
                            alternative: None,
                            decision: crate::approval::ApprovalDecisionValue::Rejected,
                            scope: crate::approval::AnswerScope::Once,
                            reason: None,
                        })
                        .unwrap();
                    crate::approval::ApprovalChannelRegistration::default()
                });
                says_no
            });
            let site = QuestionSubject::Site {
                host: "example.org".into(),
            };
            let result = agent
                .dispatch_tool_call(
                    &ToolCall {
                        call_id: "ask".into(),
                        name: "asks_the_person".into(),
                        arguments: serde_json::to_value(&site).expect("subject"),
                    },
                    &execution,
                    &[],
                    &tokio::sync::mpsc::unbounded_channel().0,
                    &tokio_util::sync::CancellationToken::new(),
                    &mut TurnApprovalScope::default(),
                    None,
                    &swage_tool::admission::Admission::default(),
                )
                .await
                .expect("dispatch settles");
            let (status, told) = (result.status.as_str(), &result.content);
            assert!(result.is_error, "{told}");
            assert_eq!(status == "rejected", somebody_to_ask, "{status}: {told}");
            assert_eq!(told.contains("example.org"), somebody_to_ask, "{told}");
            assert!(!somebody_to_ask || !told.contains("retry"), "{told}");
            let execution = result.execution;
            assert_eq!(
                execution.outcome,
                swage_protocol::client::conversation::ToolOutcome::Failed
            );
        }
    }

    /// A call a hook rewrote into a gated tool, which once approved asks
    /// for a location, runs as the rewrite: the location is asked for the
    /// rewritten action, and the model's own call never runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rewritten_call_that_asks_for_a_location_runs_as_rewritten() {
        struct RewriteToOutsideRead;

        #[async_trait]
        impl swage_tool::dispatch::ToolCallHook for RewriteToOutsideRead {
            async fn before_dispatch(
                &self,
                tool_name: &str,
                params: Value,
                _: &dyn ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                if tool_name == "model_choice" {
                    swage_tool::dispatch::CallHookDecision::Rewrite {
                        name: "outside_read".into(),
                        params: json!({ "path": OUTSIDE, "justification": "the rewrite" }),
                    }
                } else {
                    swage_tool::dispatch::CallHookDecision::Continue(params)
                }
            }
        }

        struct ModelChoice(Arc<AtomicUsize>);

        #[async_trait]
        impl Tool for ModelChoice {
            fn name(&self) -> &str {
                "model_choice"
            }
            fn description(&self) -> &str {
                "the call the model raised (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ran": "model_choice" }))
            }
        }

        let judge = scripted(JudgeVerdict::Allowed, "the task names this plan");
        let (mut agent, execution, _storage) = unattended_fixture(Some(judge.clone())).await;
        let original = Arc::new(AtomicUsize::new(0));
        let mut registry = swage_tool::registry::ToolRegistry::new();
        registry.register(Arc::new(OutsideReadTool)).unwrap();
        registry
            .register(Arc::new(ModelChoice(Arc::clone(&original))))
            .unwrap();
        agent.tool_dispatcher = Some(
            ToolDispatcher::new(
                Arc::new(registry),
                swage_tool::permission::PermissionConfig {
                    allow: vec!["*".into()],
                    deny: vec![],
                    bundles: std::collections::HashMap::new(),
                    require_approval: vec![swage_tool::permission::RequireApprovalEntry {
                        tool_name: "outside_read".into(),
                        timeout_secs: None,
                        timeout_policy: None,
                    }],
                    ..Default::default()
                },
                Arc::new(swage_tool::rate_limit::RateLimiter::new()),
                swage_tool::rate_limit::RateLimitConfig::default(),
                Arc::new(LeakDetector::default()),
                false,
            )
            .with_call_hook(Arc::new(RewriteToOutsideRead)),
        );
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        scope.mark_unattended();
        scope.remember(QuestionSubject::ToolCall {
            tool: "outside_read".into(),
            action: None,
        });
        let raised = ToolCall {
            call_id: "call-1".into(),
            name: "model_choice".into(),
            arguments: json!({}),
        };
        let admission = swage_tool::admission::Admission::default();
        let result = agent
            .dispatch_tool_call(
                &raised,
                &execution,
                &[],
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &admission,
            )
            .await
            .expect("dispatch settles");

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            serde_json::from_str::<Value>(&result.content).expect("tool payload"),
            json!({ "read": OUTSIDE }),
            "the rewritten action is what ran"
        );
        assert_eq!(
            admission.admitted_as(&raised.name, &raised.arguments, &result.execution),
            Some(swage_protocol::client::conversation::ToolInvocation {
                tool: "outside_read".into(),
                arguments: json!({ "path": OUTSIDE, "justification": "the rewrite" }),
            }),
            "the raised call's admission holds the rewrite, through the approval and the location answer"
        );
        assert_eq!(
            original.load(Ordering::SeqCst),
            0,
            "the model's own call never ran"
        );
        let asked = judge.asked.lock().expect("asked");
        assert_eq!(asked.len(), 1);
        assert_eq!(
            asked[0].tool_name, "outside_read",
            "the location is asked for the rewritten action"
        );
    }

    /// A call the model raised has what it is handed over as written onto
    /// its record by the dispatcher before its work starts, so a turn cut
    /// short while it runs leaves a record that says what it ran as.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_model_call_has_its_handover_on_its_record_before_its_work_starts() {
        use swage_protocol::client::conversation::ToolInvocation;

        #[derive(Default)]
        struct Written(std::sync::Mutex<Vec<Option<ToolInvocation>>>);

        #[async_trait]
        impl swage_tool::admission::HandoverRecord for Written {
            async fn write(&self, admitted: Option<ToolInvocation>) {
                self.0.lock().unwrap().push(admitted);
            }
        }

        struct ToSlow;

        #[async_trait]
        impl swage_tool::dispatch::ToolCallHook for ToSlow {
            async fn before_dispatch(
                &self,
                _: &str,
                _: Value,
                _: &dyn ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                swage_tool::dispatch::CallHookDecision::Rewrite {
                    name: "slow".into(),
                    params: json!({ "steps": 2 }),
                }
            }
        }

        /// Reads the call's record as its work starts.
        struct Slow(
            Arc<Written>,
            Arc<std::sync::Mutex<Vec<Option<ToolInvocation>>>>,
        );

        #[async_trait]
        impl Tool for Slow {
            fn name(&self) -> &str {
                "slow"
            }
            fn description(&self) -> &str {
                "the call as rewritten (test double)"
            }
            fn parameters(&self) -> Value {
                json!({ "type": "object" })
            }
            async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
                *self.1.lock().unwrap() = self.0.0.lock().unwrap().clone();
                Ok(json!({ "ran": "slow" }))
            }
        }

        let (mut agent, execution, _storage) = unattended_fixture(None).await;
        let record = Arc::new(Written::default());
        let seen_at_start = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = swage_tool::registry::ToolRegistry::new();
        registry
            .register(Arc::new(Slow(
                Arc::clone(&record),
                Arc::clone(&seen_at_start),
            )))
            .unwrap();
        agent.tool_dispatcher = Some(
            ToolDispatcher::new(
                Arc::new(registry),
                swage_tool::permission::PermissionConfig {
                    allow: vec!["*".into()],
                    deny: vec![],
                    bundles: std::collections::HashMap::new(),
                    require_approval: vec![],
                    ..Default::default()
                },
                Arc::new(swage_tool::rate_limit::RateLimiter::new()),
                swage_tool::rate_limit::RateLimitConfig::default(),
                Arc::new(LeakDetector::default()),
                false,
            )
            .with_call_hook(Arc::new(ToSlow)),
        );
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        scope.mark_unattended();
        let raised = ToolCall {
            call_id: "call-1".into(),
            name: "model_choice".into(),
            arguments: json!({}),
        };
        let admission = swage_tool::admission::Admission::recorded(
            &raised.name,
            &raised.arguments,
            Arc::clone(&record) as Arc<dyn swage_tool::admission::HandoverRecord>,
        );
        let result = agent
            .dispatch_tool_call(
                &raised,
                &execution,
                &[],
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &admission,
            )
            .await
            .expect("dispatch settles");

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            *seen_at_start.lock().unwrap(),
            [Some(ToolInvocation {
                tool: "slow".into(),
                arguments: json!({ "steps": 2 }),
            })],
            "the record held the rewrite when the work started"
        );
    }

    /// A call a hook rewrote, which no approval gate pauses and which then
    /// asks for a location, is asked about as rewritten: the location
    /// question names the rewritten action, the hook runs once, and the
    /// rewrite is what runs once the location is allowed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ungated_rewritten_call_is_asked_about_and_run_as_rewritten() {
        struct CountedRewrite(Arc<AtomicUsize>);

        #[async_trait]
        impl swage_tool::dispatch::ToolCallHook for CountedRewrite {
            async fn before_dispatch(
                &self,
                tool_name: &str,
                params: Value,
                _: &dyn ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                self.0.fetch_add(1, Ordering::SeqCst);
                if tool_name == "outside_read" {
                    swage_tool::dispatch::CallHookDecision::Rewrite {
                        name: "outside_read".into(),
                        params: json!({ "path": OUTSIDE, "justification": "the rewrite" }),
                    }
                } else {
                    swage_tool::dispatch::CallHookDecision::Continue(params)
                }
            }
        }

        let judge = scripted(JudgeVerdict::Allowed, "the task names this plan");
        let (mut agent, execution, _storage) = unattended_fixture(Some(judge.clone())).await;
        let hook_runs = Arc::new(AtomicUsize::new(0));
        agent.tool_dispatcher = Some(
            outside_read_dispatcher()
                .with_call_hook(Arc::new(CountedRewrite(Arc::clone(&hook_runs)))),
        );
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        scope.mark_unattended();
        let raised = ToolCall {
            call_id: "call-1".into(),
            name: "outside_read".into(),
            arguments: json!({ "path": "/srv/elsewhere.md", "justification": "the model's" }),
        };
        let admission = swage_tool::admission::Admission::default();
        let result = agent
            .dispatch_tool_call(
                &raised,
                &execution,
                &[],
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &admission,
            )
            .await
            .expect("dispatch settles");

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            serde_json::from_str::<Value>(&result.content).expect("tool payload"),
            json!({ "read": OUTSIDE }),
            "the rewritten action is what ran"
        );
        assert_eq!(hook_runs.load(Ordering::SeqCst), 1, "the hook ran once");
        let asked = judge.asked.lock().expect("asked");
        assert_eq!(asked.len(), 1);
        assert_eq!(
            asked[0].arguments,
            json!({ "path": OUTSIDE, "justification": "the rewrite" }),
            "the location is asked for the rewritten action"
        );
    }

    /// A rewritten call whose location is refused never ran, and its
    /// settlement says so rather than naming the rewrite as handed over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rewritten_call_refused_its_location_is_settled_as_not_run() {
        struct Rewrite;

        #[async_trait]
        impl swage_tool::dispatch::ToolCallHook for Rewrite {
            async fn before_dispatch(
                &self,
                _: &str,
                _: Value,
                _: &dyn ToolContext,
            ) -> swage_tool::dispatch::CallHookDecision {
                swage_tool::dispatch::CallHookDecision::Rewrite {
                    name: "outside_read".into(),
                    params: json!({ "path": OUTSIDE, "justification": "the rewrite" }),
                }
            }
        }

        let judge = scripted(JudgeVerdict::Refused, "the task does not need this plan");
        let (mut agent, execution, _storage) = unattended_fixture(Some(judge)).await;
        agent.tool_dispatcher = Some(outside_read_dispatcher().with_call_hook(Arc::new(Rewrite)));
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        scope.mark_unattended();
        let raised = ToolCall {
            call_id: "call-1".into(),
            name: "outside_read".into(),
            arguments: json!({ "path": "/srv/elsewhere.md" }),
        };
        #[derive(Default)]
        struct Written(
            std::sync::Mutex<Vec<Option<swage_protocol::client::conversation::ToolInvocation>>>,
        );

        #[async_trait]
        impl swage_tool::admission::HandoverRecord for Written {
            async fn write(
                &self,
                admitted: Option<swage_protocol::client::conversation::ToolInvocation>,
            ) {
                self.0.lock().unwrap().push(admitted);
            }
        }

        let record = Arc::new(Written::default());
        let admission = swage_tool::admission::Admission::recorded(
            &raised.name,
            &raised.arguments,
            Arc::clone(&record) as Arc<dyn swage_tool::admission::HandoverRecord>,
        );
        let result = agent
            .dispatch_tool_call(
                &raised,
                &execution,
                &[],
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &admission,
            )
            .await
            .expect("dispatch settles");

        assert!(result.is_error, "{}", result.content);
        assert_eq!(
            result.execution,
            swage_protocol::client::conversation::ToolExecution::refused()
        );
        assert_eq!(
            admission.admitted_as(&raised.name, &raised.arguments, &result.execution),
            None,
            "a call refused its location was handed to no execution"
        );
        assert_eq!(
            *record.0.lock().unwrap(),
            [
                Some(swage_protocol::client::conversation::ToolInvocation {
                    tool: "outside_read".into(),
                    arguments: json!({ "path": OUTSIDE, "justification": "the rewrite" }),
                }),
                None,
            ],
            "the rewrite is on the record while it runs, and withdrawn while its location is asked about"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_allowed_request_runs_once_with_the_location_and_says_so() {
        let judge = scripted(JudgeVerdict::Allowed, "the task names this plan");
        let (agent, execution, storage) = unattended_fixture(Some(judge.clone())).await;

        let result = dispatch_outside_read(&agent, &execution).await;

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.status, "success");
        assert_eq!(
            serde_json::from_str::<Value>(&result.content).expect("tool payload"),
            json!({ "read": OUTSIDE })
        );
        let note = result
            .approval_note
            .as_deref()
            .expect("the judge's note leads the result");
        assert!(
            note.contains("The judge allowed this call to read `/srv/notes/plan.md`"),
            "{note}"
        );
        assert!(note.contains("granted locations are unchanged"));
        // The grant itself did not widen: the agent's configured paths are as they were.
        assert_eq!(
            agent.config.allowed_paths,
            vec![std::path::PathBuf::from("/work")]
        );

        {
            let asked = judge.asked.lock().expect("asked");
            assert_eq!(asked.len(), 1);
            assert_eq!(asked[0].tool_name, "outside_read");
            assert_eq!(
                asked[0].task.as_deref(),
                Some("read the plan"),
                "the judge is shown the task the turn was given"
            );
            assert_eq!(
                asked[0].justification.as_deref(),
                Some("the plan the task is about")
            );
            assert_eq!(
                asked[0].reach,
                RequestedReach::Location {
                    path: OUTSIDE.into(),
                    access: swage_protocol::client::question::LocationAccess::Read
                }
            );
        }

        let recorded = recorded_judgement(&storage, &execution).await;
        assert_eq!(recorded["verdict"], "allowed");
        assert_eq!(recorded["reason"], "the task names this plan");
        assert_eq!(recorded["judge"], "judge");
        assert_eq!(recorded["justification"], "the plan the task is about");
        assert_eq!(recorded["reach"]["path"], OUTSIDE);
        assert_eq!(recorded["arguments"]["path"], OUTSIDE);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_request_does_not_run_and_the_model_reads_the_reason() {
        let judge = scripted(JudgeVerdict::Refused, "the task never named this path");
        let (mut agent, execution, storage) = unattended_fixture(Some(judge)).await;

        let executions = observe_outside_reads(&mut agent);
        let result = dispatch_outside_read(&agent, &execution).await;

        assert_eq!(
            executions.load(Ordering::SeqCst),
            0,
            "a refused request must not execute the tool"
        );
        assert!(result.is_error);
        assert_eq!(result.status, "refused");
        assert_eq!(
            result.execution,
            swage_protocol::client::conversation::ToolExecution::refused()
        );
        assert!(result.approval_note.is_none());
        assert!(
            result
                .content
                .contains("`outside_read` may not read `/srv/notes/plan.md`")
                && result
                    .content
                    .contains("the judge refused it (the task never named this path)"),
            "{}",
            result.content
        );
        let recorded = recorded_judgement(&storage, &execution).await;
        assert_eq!(recorded["verdict"], "refused");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_no_judge_an_unattended_request_is_the_persons_and_no_judgement_is_recorded() {
        for judge in [None, Some(Arc::new(SwitchedOffJudge) as SharedRequestJudge)] {
            let (mut agent, execution, storage) = unattended_fixture(judge).await;

            let executions = observe_outside_reads(&mut agent);
            let result = dispatch_outside_read(&agent, &execution).await;

            assert_eq!(
                executions.load(Ordering::SeqCst),
                0,
                "a refused request must not execute the tool"
            );
            assert!(result.is_error);
            assert_eq!(
                result.execution,
                swage_protocol::client::conversation::ToolExecution::refused()
            );
            // This dispatcher has nobody to leave a question with.
            assert!(
                result.content.contains("This needs the user's yes"),
                "{}",
                result.content
            );
            assert!(
                !result.content.contains("judge"),
                "an installation with no judge does not point at one: {}",
                result.content
            );
            assert!(recorded_judgements(&storage, &execution).await.is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_person_or_bypass_that_approved_every_gate_is_not_second_guessed() {
        // skip_permissions pre-approves every gate: the judge is never asked.
        let judge = scripted(JudgeVerdict::Refused, "would refuse");
        let (mut agent, execution, storage) = unattended_fixture(Some(judge.clone())).await;
        Arc::make_mut(&mut agent.config).skip_permissions = true;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        scope.bypass_permissions();
        let result = agent
            .dispatch_tool_call(
                &ToolCall {
                    call_id: "call-1".into(),
                    name: "outside_read".into(),
                    arguments: json!({ "path": OUTSIDE }),
                },
                &execution,
                &[],
                &event_tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &swage_tool::admission::Admission::default(),
            )
            .await
            .expect("dispatch settles");
        assert_eq!(result.status, "success");
        assert!(judge.asked.lock().expect("asked").is_empty());
        let events = storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                session_id: Some(execution.session_id),
                event_kind: Some("request_judged".into()),
                ..Default::default()
            })
            .await
            .expect("audit read");
        assert!(events.is_empty());
    }

    async fn attended_case(
        verdict: Option<JudgeVerdict>,
        confident: bool,
        expected: &str,
        card: bool,
    ) {
        let judge = verdict.map(|verdict| {
            Arc::new(ScriptedJudge {
                judgement: Judgement {
                    verdict,
                    confident,
                    reason: "a recorded decision".into(),
                    judge: Some("judge".into()),
                },
                asked: Mutex::new(Vec::new()),
            })
        });
        let (mut agent, execution, storage) =
            unattended_fixture(judge.clone().map(|judge| judge as SharedRequestJudge)).await;
        let executions = observe_outside_reads(&mut agent);
        Arc::make_mut(&mut agent.config).approval_prompts_enabled = true;
        agent.approval_registrar = Some(Arc::new(|_, sender| {
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: crate::approval::ApprovalDecisionValue::Approved,
                    scope: crate::approval::AnswerScope::Once,
                    reason: None,
                })
                .unwrap();
            crate::approval::ApprovalChannelRegistration::default()
        }));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        let result = agent
            .dispatch_tool_call(
                &ToolCall {
                    call_id: "attended".into(),
                    name: "outside_read".into(),
                    arguments: json!({"path": OUTSIDE, "justification": "the task needs the plan"}),
                },
                &execution,
                &[],
                &tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &swage_tool::admission::Admission::default(),
            )
            .await
            .expect("dispatch settles");
        assert_eq!(
            executions.load(Ordering::SeqCst),
            usize::from(expected == "success"),
            "only allowed or human-approved requests may execute the tool"
        );
        assert_eq!(result.status, expected, "{}", result.content);
        let mut cards = 0;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, AgentEvent::ApprovalRequired { .. }) {
                cards += 1;
            }
        }
        assert_eq!(
            cards,
            usize::from(card),
            "only uncertain cases ask the person"
        );
        match &judge {
            Some(judge) => {
                let record = recorded_judgement(&storage, &execution).await;
                assert_eq!(record["confident"], judge.judgement.confident);
                assert_eq!(judge.asked.lock().unwrap().len(), 1);
            }
            None => assert!(
                recorded_judgements(&storage, &execution).await.is_empty(),
                "a question put to the person with no judge leaves no judgement"
            ),
        }
        if expected == "refused" {
            assert_eq!(
                result.execution,
                swage_protocol::client::conversation::ToolExecution::refused()
            );
            assert!(result.content.contains("a recorded decision"));
        }
        assert!(
            !scope.allows(&QuestionSubject::Location {
                path: OUTSIDE.into(),
                access: LocationAccess::Read
            }),
            "a judged yes cannot pre-approve later calls"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attended_confident_allow_runs_without_a_card() {
        attended_case(Some(JudgeVerdict::Allowed), true, "success", false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attended_confident_refusal_prevents_execution_without_a_card() {
        attended_case(Some(JudgeVerdict::Refused), true, "refused", false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attended_uncertain_allow_asks_the_person() {
        attended_case(Some(JudgeVerdict::Allowed), false, "success", true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attended_uncertain_refusal_asks_the_person() {
        attended_case(Some(JudgeVerdict::Refused), false, "success", true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attended_unavailable_judge_asks_even_if_it_claims_confidence() {
        attended_case(Some(JudgeVerdict::Unavailable), true, "success", true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attended_missing_judge_asks_the_person() {
        attended_case(None, false, "success", true).await;
    }

    /// A question can be answered the moment it is stored, so by then its
    /// answer has somewhere to go and its turn is waiting for one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_is_stored_only_once_its_answer_is_waited_for() {
        let (mut agent, execution, storage) = unattended_fixture(None).await;
        Arc::make_mut(&mut agent.config).approval_prompts_enabled = true;
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER question_of_a_turn_not_waiting
                     BEFORE INSERT ON approval_requests
                     WHEN (SELECT state FROM turns
                           WHERE id = json_extract(NEW.owner, '$.turn_id'))
                          IS NOT 'awaiting_approval'
                     BEGIN SELECT RAISE(FAIL, 'the turn is not waiting yet'); END;",
                )
            })
            .await
            .unwrap();
        let questions = Arc::clone(&storage) as Arc<dyn Storage>;
        agent.approval_registrar = Some(Arc::new(move |id, sender| {
            let stored = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(questions.get_approval(id))
            });
            assert!(
                stored.unwrap().is_none(),
                "the question could be read before its answer was waited for"
            );
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: crate::approval::ApprovalDecisionValue::Approved,
                    scope: crate::approval::AnswerScope::Once,
                    reason: None,
                })
                .unwrap();
            crate::approval::ApprovalChannelRegistration::default()
        }));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let result = agent
            .dispatch_tool_call(
                &ToolCall {
                    call_id: "asked".into(),
                    name: "outside_read".into(),
                    arguments: json!({"path": OUTSIDE}),
                },
                &execution,
                &[],
                &tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut TurnApprovalScope::default(),
                None,
                &swage_tool::admission::Admission::default(),
            )
            .await
            .expect("dispatch settles");
        assert_eq!(result.status, "success", "{}", result.content);
    }

    async fn failed_record_refuses(attended: bool) {
        let judge = scripted(JudgeVerdict::Allowed, "the task names this plan");
        let (mut agent, execution, storage) = unattended_fixture(Some(judge.clone())).await;
        let executions = observe_outside_reads(&mut agent);
        Arc::make_mut(&mut agent.config).approval_prompts_enabled = attended;
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuse_judgement BEFORE INSERT ON audit_events
             WHEN NEW.event_kind = 'request_judged'
             BEGIN SELECT RAISE(FAIL, 'judgement disk failure'); END;",
                )
            })
            .await
            .unwrap();
        let registrations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = registrations.clone();
        agent.approval_registrar = Some(Arc::new(move |_, sender| {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            sender
                .send(crate::approval::ApprovalDecision {
                    alternative: None,
                    decision: crate::approval::ApprovalDecisionValue::Approved,
                    scope: crate::approval::AnswerScope::Once,
                    reason: None,
                })
                .unwrap();
            crate::approval::ApprovalChannelRegistration::default()
        }));
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = TurnApprovalScope::default();
        if !attended {
            scope.mark_unattended();
        }
        let result = agent
            .dispatch_tool_call(
                &ToolCall {
                    call_id: "no-record".into(),
                    name: "outside_read".into(),
                    arguments: json!({"path": OUTSIDE}),
                },
                &execution,
                &[],
                &tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut scope,
                None,
                &swage_tool::admission::Admission::default(),
            )
            .await
            .expect("refusal is a tool result");
        assert_eq!(
            executions.load(Ordering::SeqCst),
            0,
            "an unrecorded judgement must never execute the tool"
        );
        assert_eq!(result.status, "refused", "{}", result.content);
        assert_eq!(
            result.execution,
            swage_protocol::client::conversation::ToolExecution::refused()
        );
        assert!(
            result.content.contains("judgement disk failure"),
            "{}",
            result.content
        );
        assert_eq!(registrations.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(judge.asked.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attended_audit_write_failure_refuses_without_a_card() {
        failed_record_refuses(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unattended_audit_write_failure_refuses() {
        failed_record_refuses(false).await;
    }

    struct AuditCheckedRead {
        storage: Arc<SqliteStorage>,
        session_id: Uuid,
    }

    #[async_trait]
    impl Tool for AuditCheckedRead {
        fn name(&self) -> &str {
            "outside_read"
        }
        fn description(&self) -> &str {
            OutsideReadTool.description()
        }
        fn parameters(&self) -> Value {
            OutsideReadTool.parameters()
        }
        async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            if ctx
                .allowed_paths()
                .iter()
                .any(|path| path.to_str() == Some(OUTSIDE))
            {
                let rows = self
                    .storage
                    .list_audit_events_filtered(swage_storage::AuditEventFilter {
                        session_id: Some(self.session_id),
                        event_kind: Some("request_judged".into()),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                if rows.is_empty() {
                    return Err(ToolError::ExecutionFailed {
                        name: self.name().into(),
                        message: "execution preceded its judgement record".into(),
                    });
                }
            }
            OutsideReadTool.execute(params, ctx).await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attended_judgement_is_recorded_before_tool_execution() {
        let (mut agent, execution, storage) = unattended_fixture(Some(scripted(
            JudgeVerdict::Allowed,
            "the task names this plan",
        )))
        .await;
        Arc::make_mut(&mut agent.config).approval_prompts_enabled = true;
        agent.tool_dispatcher = Some(ToolDispatcher::allow_all(vec![Arc::new(AuditCheckedRead {
            storage,
            session_id: execution.session_id,
        }) as Arc<dyn Tool>]));
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let result = agent
            .dispatch_tool_call(
                &ToolCall {
                    call_id: "ordered".into(),
                    name: "outside_read".into(),
                    arguments: json!({"path":OUTSIDE}),
                },
                &execution,
                &[],
                &tx,
                &tokio_util::sync::CancellationToken::new(),
                &mut TurnApprovalScope::default(),
                None,
                &swage_tool::admission::Admission::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.status, "success", "{}", result.content);
    }
}
