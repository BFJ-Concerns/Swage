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

pub(super) struct Inbox {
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

pub(super) async fn conversation(program: Program) -> (Session<SqliteStorage>, Inbox) {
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

pub(super) fn opening() -> Vec<ChatMessage> {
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

pub(super) fn requesting(ids: &[&Value]) -> Value {
    json!({"type":"system","subtype":"status","status":"requesting","user_message_uuids":ids})
}

pub(super) async fn start_claude(stage: &mut Stage) -> Value {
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

/// `given` is what the helper found, framed so that its words are not taken for
/// the person's.
#[track_caller]
pub(super) fn assert_framed(given: &serde_json::Value, found: &str) {
    let frame = swage_core::DeliveredMaterialFrame::default();
    let given = given.as_str().expect("the program is given text");
    assert!(given.contains(found), "{given}");
    assert!(
        given.starts_with(&frame.opening) && given.ends_with(&frame.closing),
        "{given}"
    );
}

/// The helper that a turn has sent off.
pub(super) struct Helper {
    storage: Arc<SqliteStorage>,
    session: Uuid,
    thread: Uuid,
}

impl Helper {
    pub(super) fn of(session: &Session<SqliteStorage>) -> Self {
        Self {
            storage: session.storage.clone(),
            session: session.session_id,
            thread: session.thread_id,
        }
    }

    pub(super) async fn ends(&self, found: &str) {
        crate::test_support::helper_finishes(&self.storage, self.session, self.thread, found).await;
    }

    /// Waits until the program has a question open.
    async fn asked(&self) {
        while self
            .storage
            .list_pending_by_session(self.session)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// A turn of `program` that sent a helper off, and is one of those that give
/// a single answer where `waits`.
pub(super) async fn with_helper(program: Program, waits: bool) -> (Session<SqliteStorage>, Helper) {
    with_helper_under(program, waits, None).await
}

async fn with_helper_under(
    program: Program,
    waits: bool,
    hook: Option<Arc<dyn swage_hook::Hook>>,
) -> (Session<SqliteStorage>, Helper) {
    use crate::turn::steering::{HelperResults, PendingTurnHelpers};
    let (mut session, _inbox) = conversation(program).await;
    session.state.hook_registry = hook.map(|hook| {
        let mut hooks = swage_hook::HookRegistry::new();
        hooks.register(swage_hook::HookRegistration::new(hook));
        Arc::new(hooks)
    });
    let results = HelperResults::for_turn(
        &session.state,
        &swage_config::ResolvedConfig::default(),
        "gateway".into(),
        Default::default(),
        None,
    );
    session.inputs = Some(results.clone());
    if waits {
        session.helpers = Some(PendingTurnHelpers::new(results));
    }
    let helper = Helper::of(&session);
    (session, helper)
}

/// What the conversation keeps of its helpers' results, and what is known of
/// how each arrived. None may be left to be given again.
pub(super) async fn arrived(
    session: &Session<SqliteStorage>,
    turn: Uuid,
) -> Vec<(String, ReceivedBy)> {
    use swage_storage::{AgentMessageStore, MessageStore};
    assert!(
        session
            .storage
            .list_waiting_helper_results()
            .await
            .unwrap()
            .is_empty()
    );
    let kept: Vec<_> = session
        .storage
        .list_messages_by_thread(session.thread_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|message| message.origin == MessageOrigin::Delegation)
        .collect();
    let receipts = session.storage.steering_receipts(&[turn]).await.unwrap();
    assert_eq!(kept.len(), receipts.len());
    kept.into_iter()
        .map(|message| {
            let receipt = receipts
                .iter()
                .find(|receipt| receipt.offer.origin.message_id() == message.id)
                .expect("a kept result has its receipt");
            (message.content, receipt.request.clone())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_is_given_a_helpers_result_while_it_works_and_says_which_request_read_it() {
    let (session, helper) = with_helper(Program::ClaudeCode, false).await;
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                helper.ends("32 wide").await;
                let result = stage.hear().await.unwrap();
                assert_framed(&result["message"]["content"], "32 wide");
                stage.say(requesting(&[&first, &result["uuid"]])).await;
                // An unnamed response cannot identify the request that read it.
                stage.say(claude_starts("  \t")).await;
                claude_says(&mut stage, "read-it", "It fits").await;
                stage.say(claude_done()).await;
                assert!(stage.hear().await.is_none());
            })],
        )
        .await;
    assert_eq!(ran.reply(), "It fits");
    let arrived = arrived(&session, ran.turn_id).await;
    assert_eq!(arrived.len(), 1);
    assert!(arrived[0].0.contains("32 wide"));
    assert!(
        matches!(&arrived[0].1, ReceivedBy::Program { request_id, .. } if request_id == "read-it"),
        "{arrived:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn antigravity_is_given_a_helpers_result_while_it_works_and_is_known_to_have_been_sent_it() {
    let (session, helper) = with_helper(Program::Antigravity, false).await;
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let (first, _) = antigravity_opens(&mut stage).await;
                helper.ends("32 wide").await;
                let result = stage.hear().await.unwrap();
                assert_eq!(result["method"], "session/prompt");
                assert_framed(&result["params"]["prompt"][0]["text"], "32 wide");
                antigravity_ends(&mut stage, &first, "A").await;
                antigravity_ends(&mut stage, &result, "B").await;
                assert!(stage.hear().await.is_none());
            })],
        )
        .await;
    assert_eq!(ran.reply(), "AB");
    let arrived = arrived(&session, ran.turn_id).await;
    assert_eq!(arrived.len(), 1);
    assert!(
        matches!(&arrived[0].1, ReceivedBy::SentToProgram { .. }),
        "{arrived:?}"
    );
    // The conversation says no more of it than that, as of a message.
    let store = session.storage.as_ref();
    let turn = swage_storage::TurnStore::get_turn(store, ran.turn_id)
        .await
        .unwrap()
        .unwrap();
    let rows = swage_storage::MessageStore::list_messages_by_thread(store, session.thread_id)
        .await
        .unwrap();
    let shown = crate::service::recorded_turn_message_views(store, turn, rows)
        .await
        .unwrap();
    let result = shown
        .iter()
        .find(|message| message.origin == MessageOrigin::Delegation)
        .expect("the result is shown");
    assert_eq!(result.steering_sent_to.as_deref(), Some("Antigravity"));
}

/// A schedule's run or a workflow's worker gives one answer. Where a program
/// has replied and its helper's result is there after that, the program is
/// given it in the same conversation and the turn's answer has what it makes
/// of it, whatever its version can take in while it works.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_with_one_answer_hands_the_program_its_helpers_result_after_the_reply() {
    let (mut session, helper) = with_helper(Program::ClaudeCode, true).await;
    session.sends_helpers = true;
    let ran = session
        .run(
            opening(),
            "Look",
            [
                part(move |mut stage| async move {
                    claude_version(&mut stage, "2.1.247").await;
                    claude_says(&mut stage, "one", "A helper is measuring it.").await;
                    helper.ends("32 wide").await;
                    stage.say(claude_done()).await;
                }),
                part(move |mut stage| async move {
                    assert_framed(&stage.claude_prompt().await.into(), "32 wide");
                    stage.say(claude_opens("one")).await;
                    let told = super::one_way::Tools::of_claude(&stage).wait().await;
                    super::one_way::assert_comes_as_a_message(&told, "32 wide");
                    claude_says(&mut stage, "two", "It fits.").await;
                    stage.say(claude_done()).await;
                }),
            ],
        )
        .await;
    assert_eq!(ran.reply(), "A helper is measuring it.\n\nIt fits.");
    let of_claude = arrived(&session, ran.turn_id).await;
    assert_eq!(of_claude.len(), 1);
    assert!(
        matches!(&of_claude[0].1, ReceivedBy::Program { .. }),
        "{of_claude:?}"
    );

    let (session, helper) = with_helper(Program::Antigravity, true).await;
    let ran = session
        .run(
            opening(),
            "Look",
            [
                part(move |mut stage| async move {
                    let (prompt, _) = antigravity_version(&mut stage, "1.4.9").await;
                    helper.ends("32 wide").await;
                    antigravity_ends(&mut stage, &prompt, "A helper is measuring it.").await;
                }),
                part(move |mut stage| async move {
                    let (prompt, opening) = antigravity_version(&mut stage, "1.4.9").await;
                    assert_eq!(opening["method"], "session/resume");
                    assert_framed(&prompt["params"]["prompt"][0]["text"], "32 wide");
                    antigravity_ends(&mut stage, &prompt, "It fits.").await;
                }),
            ],
        )
        .await;
    assert!(ran.reply().ends_with("It fits."), "{}", ran.reply());
    assert_eq!(arrived(&session, ran.turn_id).await.len(), 1);
}

/// Claude Code can be sent a result as it works and end its reply without its
/// model having read it, as where a hook of its own drops the message. The
/// turn's one answer waits for it to be given the result again. One that its
/// model has read is given once.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_with_one_answer_goes_on_with_a_result_claude_did_not_read() {
    for read in [false, true] {
        let (session, helper) = with_helper(Program::ClaudeCode, true).await;
        let mut parts = vec![part(move |mut stage| async move {
            let first = start_claude(&mut stage).await;
            stage.say(requesting(&[&first])).await;
            helper.ends("32 wide").await;
            let result = stage.hear().await.unwrap();
            assert_framed(&result["message"]["content"], "32 wide");
            if read {
                stage.say(requesting(&[&first, &result["uuid"]])).await;
            }
            claude_says(&mut stage, "one", "Measured.").await;
            stage.say(claude_done()).await;
        })];
        if !read {
            parts.push(part(move |mut stage| async move {
                assert_framed(&stage.claude_prompt().await.into(), "32 wide");
                stage.say(claude_opens("one")).await;
                claude_says(&mut stage, "two", "It fits.").await;
                stage.say(claude_done()).await;
            }));
        }
        let ran = session.run(opening(), "Look", parts).await;
        let reply = if read {
            "Measured."
        } else {
            "Measured.\n\nIt fits."
        };
        assert_eq!(ran.reply(), reply);
        let arrived = arrived(&session, ran.turn_id).await;
        assert_eq!(arrived.len(), 1, "{arrived:?}");
    }
}

/// Antigravity refuses what it is sent while it has a question open. A result
/// it refused, and one still held back for such a question when its reply
/// ends, are given to it after the reply, and one it took is given once.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_with_one_answer_goes_on_with_a_result_antigravity_did_not_take() {
    for case in ["refused", "held back", "taken"] {
        let (session, helper) = with_helper(Program::Antigravity, true).await;
        if case == "held back" {
            std::fs::remove_dir(session.workspace().join(".git")).unwrap();
        }
        let mut parts = vec![part(move |mut stage| async move {
            let (first, _) = antigravity_opens(&mut stage).await;
            if case == "held back" {
                stage.say(json!({
                    "jsonrpc":"2.0", "id":"leave", "method":"session/request_permission",
                    "params":{"sessionId":"conversation-1","toolCall":command("make"),
                        "options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}
                })).await;
                helper.asked().await;
                helper.ends("32 wide").await;
                // Long enough to be looked for, and nothing is sent.
                assert!(
                    tokio::time::timeout(Duration::from_millis(450), stage.hear())
                        .await
                        .is_err()
                );
                antigravity_ends(&mut stage, &first, "A").await;
                return;
            }
            helper.ends("32 wide").await;
            let result = stage.hear().await.unwrap();
            assert_framed(&result["params"]["prompt"][0]["text"], "32 wide");
            if case == "refused" {
                stage
                    .say(json!({"id":result["id"],"error":{
                        "code":-32603,"message":"waiting for permission"
                    }}))
                    .await;
                antigravity_ends(&mut stage, &first, "A").await;
            } else {
                antigravity_ends(&mut stage, &first, "A").await;
                antigravity_ends(&mut stage, &result, "B").await;
            }
        })];
        if case != "taken" {
            parts.push(part(move |mut stage| async move {
                let (prompt, _) = antigravity_opens(&mut stage).await;
                assert_framed(&prompt["params"]["prompt"][0]["text"], "32 wide");
                antigravity_ends(&mut stage, &prompt, "It fits.").await;
            }));
        }
        let ran = session.run(opening(), "Look", parts).await;
        let last = if case == "taken" { "B" } else { "It fits." };
        assert!(ran.reply().ends_with(last), "{case}: {}", ran.reply());
        assert_eq!(arrived(&session, ran.turn_id).await.len(), 1, "{case}");
    }
}

/// A program is told that a result was kept from it, and why, where a hook
/// keeps what a helper found to itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_told_that_a_helpers_result_was_kept_from_it() {
    use swage_hook::{Hook, HookEvent, HookOutcome};

    struct KeepsResults;

    #[async_trait::async_trait]
    impl Hook for KeepsResults {
        fn name(&self) -> &str {
            "keeps-results"
        }

        async fn execute(&self, event: &HookEvent) -> HookOutcome {
            match event {
                HookEvent::MessageReceive { kind, .. } if kind == "result" => {
                    HookOutcome::Block("quarantined".into())
                }
                _ => HookOutcome::Continue,
            }
        }
    }

    let (session, helper) =
        with_helper_under(Program::ClaudeCode, false, Some(Arc::new(KeepsResults))).await;
    let ran = session
        .run(
            opening(),
            "Look",
            [part(move |mut stage| async move {
                let first = start_claude(&mut stage).await;
                stage.say(requesting(&[&first])).await;
                helper.ends("32 wide").await;
                let told = stage.hear().await.unwrap();
                let content = &told["message"]["content"];
                assert_framed(content, "quarantined");
                assert!(!content.to_string().contains("32 wide"), "{content}");
                stage.say(requesting(&[&first, &told["uuid"]])).await;
                claude_says(&mut stage, "read-it", "It was kept back").await;
                stage.say(claude_done()).await;
                assert!(stage.hear().await.is_none());
            })],
        )
        .await;
    assert_eq!(ran.reply(), "It was kept back");
    let arrived = arrived(&session, ran.turn_id).await;
    assert_eq!(arrived.len(), 1);
    assert!(arrived[0].0.contains("quarantined"), "{arrived:?}");
}

/// Each reply of a turn that goes on with its helpers' results is seen by the
/// steps after it, before the program is asked for the next. One a required
/// step fails on ends the turn there.
#[tokio::test(flavor = "multi_thread")]
async fn the_steps_after_a_reply_see_each_reply_of_a_turn_with_helpers() {
    for fails in [false, true] {
        let (mut session, helper) = with_helper(Program::ClaudeCode, true).await;
        session.steps = Some(Arc::new(Steps {
            fails,
            ..Steps::default()
        }));
        let mut parts = vec![part(move |mut stage| async move {
            claude_version(&mut stage, "2.1.247").await;
            claude_says(&mut stage, "one", "A helper is measuring it.").await;
            helper.ends("32 wide").await;
            stage.say(claude_done()).await;
        })];
        if !fails {
            parts.push(part(move |mut stage| async move {
                assert_framed(&stage.claude_prompt().await.into(), "32 wide");
                stage.say(claude_opens("one")).await;
                claude_says(&mut stage, "two", "It fits.").await;
                stage.say(claude_done()).await;
            }));
        }
        let ran = session.run(opening(), "Look", parts).await;
        if fails {
            assert!(matches!(ran.result, Err(AgentError::RequiredStepFailed(_))));
            assert_eq!(ran.shown(), "");
        } else {
            assert_eq!(ran.reply(), "Rewritten.\n\nRewritten.");
            assert_eq!(ran.shown(), "Rewritten.\n\nRewritten.");
        }
    }
}

/// Two helpers finish while Antigravity works, and Antigravity refuses the
/// first while other work holds the store across the next poll for messages.
/// Neither the refusal nor the poll stalls the turn or the store, and both
/// results reach Antigravity.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_result_while_the_store_is_busy_does_not_hold_up_antigravity() {
    let (session, helper) = with_helper(Program::Antigravity, true).await;
    let storage = Arc::clone(&session.storage);
    let parts = vec![
        part(move |mut stage| async move {
            let (first, _) = antigravity_opens(&mut stage).await;
            helper.ends("32 wide").await;
            let refused = stage.hear().await.unwrap();
            assert_framed(&refused["params"]["prompt"][0]["text"], "32 wide");
            helper.ends("18 tall").await;

            let (is_held, held) = tokio::sync::oneshot::channel();
            let busy = tokio::spawn({
                let storage = Arc::clone(&storage);
                async move {
                    storage
                        .with_conn(move |_| {
                            let _ = is_held.send(());
                            std::thread::sleep(Duration::from_millis(350));
                            Ok(())
                        })
                        .await
                }
            });
            held.await.unwrap();
            // Let the 200 ms offer poll reach the store while it is still held,
            // then refuse the first prompt so refusal and poll contend.
            tokio::time::sleep(Duration::from_millis(230)).await;
            stage
                .say(json!({
                    "id": refused["id"],
                    "error": { "code": -32603, "message": "waiting for permission" }
                }))
                .await;
            let second = stage.hear().await.unwrap();
            assert_framed(&second["params"]["prompt"][0]["text"], "18 tall");
            antigravity_ends(&mut stage, &first, "A").await;
            antigravity_ends(&mut stage, &second, "B").await;
            busy.await.unwrap().unwrap();
        }),
        part(move |mut stage| async move {
            let (prompt, _) = antigravity_opens(&mut stage).await;
            assert_framed(&prompt["params"]["prompt"][0]["text"], "32 wide");
            antigravity_ends(&mut stage, &prompt, "It fits.").await;
        }),
    ];
    let ran = tokio::time::timeout(
        Duration::from_secs(15),
        session.run(opening(), "Look", parts),
    )
    .await
    .expect("refusing a result while the store is busy does not stall Antigravity");
    assert!(ran.reply().ends_with("It fits."), "{}", ran.reply());
    assert_eq!(arrived(&session, ran.turn_id).await.len(), 2);
    tokio::time::timeout(
        Duration::from_secs(2),
        session.storage.with_conn(|_| Ok(())),
    )
    .await
    .expect("the store stays usable")
    .unwrap();
}
