//! Exercise both protocols against the real turn queue and admission rules.
use super::*;
use crate::websocket::ServerEvent;
use swage_config::{ModelEndpointConfig, Protocol, ProviderEndpointConfig};
use swage_core::ContentPart;
use swage_storage::{
    ApprovalStore, MessageOrigin, NewQueuedTurnInput, QueuedTurnOptions, SqliteStorage,
    TurnQueueStore,
};

const PICTURE: &str = "data:image/png;base64,YWJj";

struct Inbox {
    events: mpsc::UnboundedReceiver<ServerEvent>,
    storage: Arc<SqliteStorage>,
    session: Uuid,
}

impl Inbox {
    async fn send(&mut self, messages: &[&str]) {
        let Some(ServerEvent::SteeringAvailable { turn_id, thread_id }) = self.events.recv().await
        else {
            panic!("the conversation never offered Steer");
        };
        for text in messages {
            self.storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    session_id: self.session,
                    thread_id,
                    content: (*text).into(),
                    client_id: Some(Uuid::new_v4()),
                    origin: MessageOrigin::User,
                    attended: true,
                    own_turn: false,
                    delivery_targets: vec![],
                    requested_model: None,
                    turn_options: Some(QueuedTurnOptions {
                        steer_turn_id: Some(turn_id),
                        ..Default::default()
                    }),
                    skill_names: vec![],
                    attachments: vec![json!({"kind":"image_url","url":PICTURE})],
                    schedule_run_id: None,
                    channel_message_ids: vec![],
                    limits_handed_on: None,
                })
                .await
                .unwrap();
        }
    }
}

async fn conversation(program: Program) -> (Session<SqliteStorage>, Inbox) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let mut session = Session::on(program, storage.clone()).await;
    let mut config = swage_config::ResolvedConfig::default();
    let protocol = match program {
        Program::ClaudeCode => Protocol::ClaudeSubscription,
        Program::Antigravity => Protocol::Antigravity,
        Program::Codex => unreachable!(),
    };
    config.models.default = "a".into();
    config.models.entries.insert(
        "a".into(),
        ModelEndpointConfig {
            provider_id: "p".into(),
            model_id: "a".into(),
            ..Default::default()
        },
    );
    config.providers.entries.insert(
        "p".into(),
        ProviderEndpointConfig {
            protocol,
            ..Default::default()
        },
    );
    let (tx, events) = mpsc::unbounded_channel();
    session.inputs =
        Some(crate::turn::steering::Corrections::for_turn(&session.state, &config, &tx).unwrap());
    let inbox = Inbox {
        events,
        storage,
        session: session.session_id,
    };
    (session, inbox)
}

fn opening() -> Vec<ChatMessage> {
    vec![ChatMessage::new_parts(
        Role::User,
        vec![
            ContentPart::Text {
                text: "Look".into(),
            },
            ContentPart::ImageUrl {
                url: PICTURE.into(),
            },
        ],
    )]
}

fn requesting(ids: &[&Value]) -> Value {
    json!({"type":"system","subtype":"status","status":"requesting","user_message_uuids":ids})
}

async fn start_claude(stage: &mut Stage) -> Value {
    claude_version(stage, "2.1.358").await
}

async fn claude_version(stage: &mut Stage, version: &str) -> Value {
    let first = stage.hear().await.unwrap();
    assert_eq!(first["message"]["content"][1]["source"]["data"], "YWJj");
    let mut init = claude_opens("one");
    init["claude_code_version"] = json!(version);
    stage.say(init).await;
    first["uuid"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_follows_a_correction_across_a_result_and_matches_each_request_id() {
    let (session, mut inbox) = conversation(Program::ClaudeCode).await;
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                inbox.send(&["/change", "again"]).await;
                let change = stage.hear().await.unwrap();
                let content = &change["message"]["content"];
                assert_eq!(content[0]["text"], "/change");
                assert_eq!(content[1]["source"]["data"], "YWJj");
                assert_eq!(change["client_composed"], true);
                stage.say(requesting(&[&first, &change["uuid"]])).await;
                claude_says(&mut stage, "first", "Blue").await;
                let late = stage.hear().await.unwrap();
                assert_eq!(late["message"]["content"][0]["text"], "again");
                stage.say(claude_done()).await;
                stage.say(requesting(&[&late["uuid"]])).await;
                claude_says(&mut stage, "second", "Sky").await;
                stage.say(claude_done()).await;
                assert!(stage.hear().await.is_none());
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Blue\n\nSky");
    let receipts = session
        .storage
        .steering_receipts(&[ran.turn_id])
        .await
        .unwrap();
    let ids: Vec<_> = receipts
        .iter()
        .map(|receipt| match &receipt.request {
            ReceivedBy::Program { request_id, .. } => request_id.as_str(),
            _ => panic!("expected a model request"),
        })
        .collect();
    assert_eq!(ids, ["first", "second"]);
    assert!(
        session
            .storage
            .list_queued_turn_inputs(session.session_id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_replay_without_a_request_does_not_consume_a_message_on_stop() {
    let (mut session, mut inbox) = conversation(Program::ClaudeCode).await;
    session.stops_once_shown = Some("Stopping");
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                inbox.send(&["Keep this"]).await;
                let mut echoed = stage.hear().await.unwrap();
                echoed["isReplay"] = json!(true);
                stage.say(echoed).await;
                claude_says(&mut stage, "original", "Stopping").await;
                assert!(stage.hear().await.is_none());
            })],
        )
        .await;
    assert!(ran.result.is_err());
    let queued = session
        .storage
        .list_queued_turn_inputs(session.session_id)
        .await
        .unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].content, "Keep this");
}

/// A message the program is handed while the turn's ending stands is work
/// again, and whatever followed that ending learns so while the program is
/// still at it.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_after_a_finished_reply_tells_its_follow_up_that_the_work_goes_on() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use swage_agent::context::TurnExecutionContext;
    use swage_agent::continuation::{CompletedReply, Continuation, ContinueTurn};

    #[derive(Default)]
    struct FollowUp {
        goes_on: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ContinueTurn for FollowUp {
        async fn after_reply(
            &self,
            reply: CompletedReply<'_>,
        ) -> Result<Option<Continuation>, AgentError> {
            if reply.round > 1 {
                return Ok(None);
            }
            self.goes_on.store(false, Ordering::SeqCst);
            Ok(Some(Continuation {
                prompt: "follow-up".into(),
                text: ReplyText::OnlyWithWork { besides: "note" },
            }))
        }

        async fn work_goes_on(&self, _: &TurnExecutionContext) -> Result<(), AgentError> {
            self.goes_on.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn learns(follow_up: &FollowUp) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !follow_up.goes_on.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the follow-up learns that the work goes on");
    }

    for program in [Program::ClaudeCode, Program::Antigravity] {
        let (mut session, mut inbox) = conversation(program).await;
        let follow_up = Arc::new(FollowUp::default());
        session.continuation = Some(follow_up.clone());
        let finishes = part(move |mut stage: Stage| async move {
            if program == Program::ClaudeCode {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                claude_says(&mut stage, "one", "Finished.").await;
                stage.say(claude_done()).await;
            } else {
                let (first, _) = antigravity_opens(&mut stage).await;
                antigravity_ends(&mut stage, &first, "Finished.").await;
            }
        });
        let answers = part(move |mut stage: Stage| async move {
            if program == Program::ClaudeCode {
                let asked = stage.hear().await.unwrap();
                assert!(!asked.to_string().contains("YWJj"), "it has the picture");
                assert!(!follow_up.goes_on.load(Ordering::SeqCst));
                let mut init = claude_opens("one");
                init["claude_code_version"] = json!("2.1.358");
                stage.say(init).await;
                stage.say(requesting(&[&asked["uuid"]])).await;
                inbox.send(&["One more thing"]).await;
                let sent = stage.hear().await.unwrap();
                learns(&follow_up).await;
                stage
                    .say(requesting(&[&asked["uuid"], &sent["uuid"]]))
                    .await;
                claude_says(&mut stage, "two", "Of course.").await;
                stage.say(claude_done()).await;
            } else {
                let (asked, _) = antigravity_opens(&mut stage).await;
                assert!(!asked.to_string().contains("YWJj"), "it has the picture");
                assert!(!follow_up.goes_on.load(Ordering::SeqCst));
                inbox.send(&["One more thing"]).await;
                let sent = prompt(&mut stage, "One more thing").await;
                // It turns to the message once the prompt before has ended.
                antigravity_ends(&mut stage, &asked, "Of ").await;
                learns(&follow_up).await;
                antigravity_ends(&mut stage, &sent, "course.").await;
            }
            assert!(stage.hear().await.is_none());
        });
        let ran = session.run(opening(), "Look", [finishes, answers]).await;
        assert_eq!(ran.reply(), "Finished.\n\nOf course.");
    }
}

async fn prompt(stage: &mut Stage, text: &str) -> Value {
    let message = stage.hear().await.unwrap();
    assert_eq!(message["method"], "session/prompt");
    assert_eq!(message["params"]["sessionId"], "conversation-1");
    assert_eq!(message["params"]["prompt"][0]["text"], text);
    assert_eq!(
        message["params"]["prompt"][1],
        json!({"type":"image","mimeType":"image/png","data":"YWJj"})
    );
    message
}

#[tokio::test(flavor = "multi_thread")]
async fn antigravity_keeps_late_text_and_waits_for_the_last_prompt() {
    let (session, mut inbox) = conversation(Program::Antigravity).await;
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let (first, _) = antigravity_opens(&mut stage).await;
                assert_eq!(first["params"]["prompt"][1]["data"], "YWJj");
                inbox.send(&["/change", "again"]).await;
                let change = prompt(&mut stage, "/change").await;
                antigravity_ends(&mut stage, &first, "A").await;
                let late = prompt(&mut stage, "again").await;
                antigravity_ends(&mut stage, &change, "B").await;
                antigravity_ends(&mut stage, &late, "C").await;
                assert!(stage.hear().await.is_none());
            })],
        )
        .await;
    assert_eq!(ran.reply(), "ABC");
    let receipts = session
        .storage
        .steering_receipts(&[ran.turn_id])
        .await
        .unwrap();
    assert_eq!(receipts.len(), 2);
    assert!(
        receipts
            .iter()
            .all(|r| matches!(r.request, ReceivedBy::SentToProgram { .. }))
    );
    assert!(
        session
            .storage
            .list_queued_turn_inputs(session.session_id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn antigravity_refusal_keeps_the_input_but_stop_after_sending_does_not_resubmit() {
    for refused in [true, false] {
        let (mut session, mut inbox) = conversation(Program::Antigravity).await;
        session.stops_once_shown = (!refused).then_some("Stopping");
        let exchange = part(move |mut stage| async move {
            let (first, _) = antigravity_opens(&mut stage).await;
            inbox.send(&["once"]).await;
            let change = prompt(&mut stage, "once").await;
            if refused {
                stage.say(json!({"id":change["id"],"error":{"code":-32603,"message":"waiting for permission"}})).await;
                antigravity_ends(&mut stage, &first, "Original").await;
            } else {
                stage
                    .say(json!({"method":"session/update","params":{"update":{
                        "sessionUpdate":"agent_message_chunk","content":{"text":"Stopping"}
                    }}}))
                    .await;
            }
            assert!(stage.hear().await.is_none());
        });
        let ran = session.run(opening(), "Look", [exchange]).await;
        if refused {
            assert_eq!(ran.reply(), "Original")
        } else {
            assert!(ran.result.is_err())
        }
        assert_eq!(
            session
                .storage
                .list_queued_turn_inputs(session.session_id)
                .await
                .unwrap()
                .len(),
            usize::from(refused)
        );
        assert_eq!(
            session
                .storage
                .steering_receipts(&[ran.turn_id])
                .await
                .unwrap()
                .len(),
            usize::from(!refused)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_steer_on_an_older_program_or_an_unmatched_opening_id() {
    for (program, version) in [
        (Program::Antigravity, "1.4.9"),
        (Program::ClaudeCode, "2.1.247"),
        (Program::ClaudeCode, "2.1.358"),
    ] {
        let (session, mut inbox) = conversation(program).await;
        let ran = session
            .run(
                opening(),
                "Look",
                [part(move |mut stage| async move {
                    if program == Program::Antigravity {
                        let (prompt, _) = antigravity_version(&mut stage, version).await;
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        antigravity_ends(&mut stage, &prompt, "Done").await;
                    } else {
                        let first = claude_version(&mut stage, version).await;
                        let id = if version == "2.1.247" {
                            first
                        } else {
                            json!(Uuid::new_v4())
                        };
                        stage.say(requesting(&[&id])).await;
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        claude_says(&mut stage, "one", "Done").await;
                        stage.say(claude_done()).await;
                    }
                })],
            )
            .await;
        assert_eq!(ran.reply(), "Done");
        assert!(inbox.events.try_recv().is_err());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn antigravity_waits_for_the_persons_decision_before_forwarding_a_correction() {
    let (session, mut inbox) = conversation(Program::Antigravity).await;
    std::fs::remove_dir(session.workspace().join(".git")).unwrap();
    let state = session.state.clone();
    let exchange = part(move |mut stage| async move {
        let (first, _) = antigravity_opens(&mut stage).await;
        stage.say(json!({
            "jsonrpc":"2.0", "id":"leave", "method":"session/request_permission",
            "params":{"sessionId":"conversation-1","toolCall":command("make"),
                "options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}
        })).await;
        let approval = loop {
            if let Some(approval) = inbox
                .storage
                .list_pending_by_session(inbox.session)
                .await
                .unwrap()
                .pop()
            {
                break approval;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        inbox.send(&["Skip the build"]).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(450), stage.hear())
                .await
                .is_err()
        );
        crate::approval_scope::decide_approval(
            &state,
            &approval,
            swage_agent::ApprovalDecision {
                alternative: None,
                decision: ApprovalDecisionValue::Rejected,
                scope: AnswerScope::Once,
                reason: None,
            },
        )
        .await
        .unwrap_or_else(|_| panic!("the answer is taken"));
        let denial = stage.hear().await.unwrap();
        assert_eq!(denial["id"], "leave");
        assert_eq!(denial["result"]["outcome"]["optionId"], "no");
        let change = prompt(&mut stage, "Skip the build").await;
        antigravity_ends(&mut stage, &first, "A").await;
        antigravity_ends(&mut stage, &change, "B").await;
    });
    let ran = session.run(opening(), "Look", [exchange]).await;
    assert_eq!(ran.reply(), "AB");
}
