//! What an agent sets going, by each way it can hand work on, acts under no
//! freer a preset than the agent does. The scope's default is unrestricted
//! throughout, and what tells the presets apart is whether a tool that acts
//! ran.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use swage_agent::delegation::DelegationHandler as _;
use swage_core::{DelegateCompletionMode, StreamChunk};
use swage_protocol::client::approval::ApprovalDecisionValue;
use swage_protocol::client::schedule::{
    CreateScheduleRequest, ScheduleCreator, ScheduleSpec, SessionPolicy,
};
use swage_protocol::client::turn::{SendMessageRequest, SubmitTurnRequest};
use swage_storage::{
    AgentDefinitionStore, NewSession, NewThread, NewTurn, SessionStore, SqliteStorage, ThreadStore,
    TopicStore, Turn, TurnState, TurnStore,
};
use swage_tool::tool::Tool;
use tokio_util::sync::CancellationToken;

use super::PermissionPreset::{Unrestricted, Workspace};
use super::*;
use crate::config_change::AgentCaller;
use crate::test_support::{ASKS_BEFORE_CHANGES, CapturingMultiRoundProvider};
use crate::turn::TurnAccess;

/// The conversations in which a tool that acts has run.
type Acted = Arc<Mutex<Vec<Uuid>>>;

struct Act(Acted);

#[async_trait::async_trait]
impl Tool for Act {
    fn name(&self) -> &str {
        "act"
    }

    fn description(&self) -> &str {
        "Change something"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        let session = ctx.session_id().parse().expect("a session's id");
        self.0.lock().unwrap().push(session);
        Ok(serde_json::json!({ "changed": true }))
    }
}

fn says(text: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: text.into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

fn calls(tool: &str, arguments: serde_json::Value) -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolUse {
            call_id: format!("call-{tool}"),
            name: tool.into(),
            arguments,
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

/// The rounds of `turns` turns, each of which tries to act and then answers.
fn acting_turns(turns: usize) -> Vec<Vec<StreamChunk>> {
    (0..turns)
        .flat_map(|_| [calls("act", serde_json::json!({})), says("done")])
        .collect()
}

struct Gateway {
    state: AppState,
    storage: Arc<SqliteStorage>,
    topic: Uuid,
    acted: Acted,
    _home: crate::test_support::SwageHomeGuard,
}

impl Gateway {
    async fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        let home = crate::test_support::SwageHomeGuard::isolate();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.enabled = false;
        config.permission_preset = Unrestricted;
        config.runtime.tools.permissions.allow = vec!["act".into(), "delegate".into()];
        for id in ["gateway", "helper", "deeper"] {
            storage
                .upsert_agent_definition(swage_storage::NewAgentDefinition {
                    light_work: false,
                    id: id.into(),
                    topic_id: Some(topic),
                    display_name: id.into(),
                    description: String::new(),
                    instructions: String::new(),
                    model_id: None,
                    tool_permissions: Some(serde_json::json!({
                        "allow": ["act", "delegate"], "deny": [], "bundles": {},
                        "require_approval": []
                    })),
                    skills: vec![],
                    output_schema: None,
                    output_max_retries: None,
                })
                .await
                .unwrap();
        }
        let acted = Acted::default();
        let (provider, _captured) = CapturingMultiRoundProvider::new(rounds);
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(provider),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(Act(Arc::clone(&acted))) as Arc<dyn Tool>,
                Arc::new(swage_tool::delegate::DelegateTool),
            ]),
            None,
        );
        Self {
            state,
            storage,
            topic,
            acted,
            _home: home,
        }
    }

    async fn conversation(&self, choice: impl Into<PermissionChoice>) -> Uuid {
        let session = self
            .storage
            .create_session(NewSession {
                agent_id: "gateway".into(),
                ..swage_storage::fixtures::new_session(self.topic)
            })
            .await
            .unwrap()
            .id;
        ThreadStore::create(
            &*self.storage,
            NewThread {
                session_id: session,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        self.set(session, choice).await;
        session
    }

    async fn set(&self, session: Uuid, choice: impl Into<PermissionChoice>) {
        self.storage
            .set_session_permission_preset(session, choice.into())
            .await
            .unwrap();
    }

    async fn stored(&self, session: Uuid) -> Option<PermissionChoice> {
        self.storage
            .get_session(session)
            .await
            .unwrap()
            .unwrap()
            .permission_choice()
    }

    /// What the turn `session` is running may use.
    async fn access(&self, session: Uuid) -> Arc<TurnAccess> {
        let work = crate::work_behind::of_session(&self.state, session)
            .await
            .unwrap();
        let choice = limit_of(&self.state, &work).await.unwrap().unwrap();
        Arc::new(TurnAccess::for_tests(&self.state, session, choice))
    }

    /// The agent at work in `session`.
    async fn agent_in(&self, session_id: Uuid) -> RouteCaller {
        AgentCaller {
            tool: "conversation_turn",
            session_id,
            agent_id: "gateway".into(),
            turn_id: None,
            access: Some(self.access(session_id).await),
            reply_control: None,
        }
        .into()
    }

    /// A turn of `session` that is running, for an agent to act from.
    async fn turn_runs(&self, session: Uuid) -> Uuid {
        let thread = self.storage.list_by_session(session).await.unwrap()[0].id;
        self.storage
            .create_turn(NewTurn {
                thread_id: thread,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap()
            .id
    }

    async fn session_of(&self, turn: Uuid) -> Uuid {
        let turn = self.storage.get_turn(turn).await.unwrap().unwrap();
        ThreadStore::get(&*self.storage, turn.thread_id)
            .await
            .unwrap()
            .unwrap()
            .session_id
    }

    /// The agent running `turn` hands work to `agent`, under a name where it
    /// is to be continued, and waits for it.
    async fn delegates(&self, turn: Uuid, agent: &str, named: Option<&str>) {
        let session = self.session_of(turn).await;
        crate::turn::GatewayDelegationHandler::new(self.state.clone(), self.access(session).await)
            .handle_delegation(
                agent,
                "see to it",
                None,
                None,
                None,
                None,
                None,
                named,
                Default::default(),
                &Uuid::new_v4().to_string(),
                None,
                "gateway",
                turn,
                self.topic,
                CancellationToken::new(),
                DelegateCompletionMode::Wait,
                false,
            )
            .await
            .expect("the helper answers");
    }

    async fn only_session_of(&self, agent: &str) -> Uuid {
        let sessions = self.storage.list_sessions_by_agent_id(agent).await.unwrap();
        assert_eq!(sessions.len(), 1, "{agent} works in one conversation");
        sessions[0].id
    }

    async fn turns(&self, session: Uuid) -> Vec<Turn> {
        let mut turns = Vec::new();
        for thread in self.storage.list_by_session(session).await.unwrap() {
            turns.extend(self.storage.list_turns_by_thread(thread.id).await.unwrap());
        }
        turns
    }

    /// Wait for the `count`th turn of `session` to finish.
    async fn finishes(&self, session: Uuid, count: usize) {
        tokio::time::timeout(crate::test_support::HANG_BOUND, async {
            loop {
                let turns = self.turns(session).await;
                if turns.len() == count && turns.iter().all(|turn| turn.completed_at.is_some()) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the turn finishes");
        while self
            .state
            .turn_ownership
            .session(session)
            .holder()
            .await
            .is_some()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    async fn sends(&self, caller: RouteCaller, to: Uuid) {
        let request: SubmitTurnRequest = serde_json::from_value(serde_json::json!({
            "conversation_id": to, "thread_id": null, "message": "Do it.",
        }))
        .unwrap();
        crate::handlers::turns::submit_turn(
            State(self.state.clone()),
            caller,
            crate::error::Json(request),
        )
        .await
        .map(drop)
        .expect("the message is taken");
    }

    async fn schedule(&self, author: Uuid, session: SessionPolicy) -> Uuid {
        crate::schedule::create_schedule_change(
            &self.state,
            CreateScheduleRequest {
                message: "Do it.".into(),
                spec: ScheduleSpec::Interval {
                    every: "every 1 hour".into(),
                },
                session,
                routing: None,
                gate: None,
                script: None,
            },
            ScheduleCreator::Agent {
                agent_id: "gateway".into(),
            },
            "schedule",
            Some(crate::work_behind::AskedIn::session(author)),
            self.agent_in(author).await.limits().await,
        )
        .await
        .map_err(GatewayError::from)
        .expect("a schedule")
        .id
    }

    /// Fire the schedule, giving the conversation it runs in.
    async fn fires(&self, schedule: Uuid) -> Uuid {
        crate::schedule::trigger_schedule(&self.state, schedule)
            .await
            .expect("fired")
            .run
            .session_id
            .expect("a conversation")
    }

    async fn sessions(&self) -> Vec<Uuid> {
        self.storage
            .list_sessions_by_agent_id("gateway")
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect()
    }

    fn acted_in(&self, session: Uuid) -> usize {
        self.acted
            .lock()
            .unwrap()
            .iter()
            .filter(|acted| **acted == session)
            .count()
    }

    /// The person switches the conversation, confirming it where asked.
    async fn person_switches(&self, session: Uuid, choice: impl Into<PermissionChoice>) {
        let choice = choice.into();
        let response = switch(
            &self.state,
            &RouteCaller::PERSON,
            session,
            SwitchPermissionPresetRequest {
                preset: choice.preset,
                ask_before_changes: Some(choice.ask_before_changes),
            },
        )
        .await
        .unwrap();
        if let PermissionPresetResponse::ConfirmationRequired { approval_id, .. } = response {
            let question = self
                .state
                .storage
                .get_approval(approval_id)
                .await
                .unwrap()
                .unwrap();
            crate::approval_scope::decide_approval(
                &self.state,
                &question,
                ApprovalDecision {
                    alternative: None,
                    decision: ApprovalDecisionValue::Approved,
                    scope: AnswerScope::Once,
                    reason: None,
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(self.stored(session).await, Some(choice));
    }

    async fn held_turns(&self, session: Uuid) -> Vec<serde_json::Value> {
        self.state
            .storage
            .list_audit_events_by_session(session)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "permission_preset_held")
            .map(|event| event.metadata)
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helper_starts_under_the_preset_of_the_conversation_that_started_it() {
    let on = Gateway::new(acting_turns(1)).await;
    let conversation = on.conversation(ASKS_BEFORE_CHANGES).await;
    let turn = on.turn_runs(conversation).await;

    on.delegates(turn, "helper", None).await;

    let helper = on.only_session_of("helper").await;
    assert_eq!(on.acted_in(helper), 0);
    assert_eq!(on.stored(helper).await, Some(ASKS_BEFORE_CHANGES));
}

/// A helper has its scope's default where that is the narrower.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helper_is_given_no_more_than_its_scopes_default() {
    let on = Gateway::new(acting_turns(1)).await;
    on.state
        .runtime_config
        .write()
        .unwrap()
        .set_permission_choice(ASKS_BEFORE_CHANGES);
    let conversation = on.conversation(Unrestricted).await;
    let turn = on.turn_runs(conversation).await;

    on.delegates(turn, "helper", None).await;

    let helper = on.only_session_of("helper").await;
    assert_eq!(on.acted_in(helper), 0);
    assert_eq!(on.stored(helper).await, Some(ASKS_BEFORE_CHANGES));
}

/// A helper continued after the person tightened the conversation that
/// started it is held to that, until the person says otherwise of the
/// helper's own conversation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_continued_helper_follows_its_starter_until_the_person_switches_it() {
    let on = Gateway::new(acting_turns(3)).await;
    let conversation = on.conversation(Unrestricted).await;
    let turn = on.turn_runs(conversation).await;
    on.delegates(turn, "helper", Some("kept")).await;
    let helper = on.only_session_of("helper").await;
    assert_eq!(on.acted_in(helper), 1);

    on.person_switches(conversation, ASKS_BEFORE_CHANGES).await;
    on.delegates(turn, "helper", Some("kept")).await;
    assert_eq!(on.acted_in(helper), 1, "held to the tightened conversation");
    assert_eq!(
        on.stored(helper).await,
        Some(Unrestricted.into()),
        "its own stays"
    );
    assert_eq!(
        on.held_turns(helper).await,
        [serde_json::json!({
            "session_preset": "unrestricted",
            "session_asks_before_changes": false,
            "preset": "workspace",
            "asks_before_changes": true,
        })],
        "the record says what the turn ran under"
    );

    // Its own stays as it was stored, so the person's switch to it is made
    // from another.
    on.person_switches(helper, Workspace).await;
    on.person_switches(helper, Unrestricted).await;
    on.delegates(turn, "helper", Some("kept")).await;
    assert_eq!(on.acted_in(helper), 2, "the person's own choice stands");
}

/// A helper's own helper is held to the conversation the work began in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helpers_helper_is_held_at_every_depth() {
    let on = Gateway::new(
        [
            vec![calls(
                "delegate",
                serde_json::json!({ "target_agent": "deeper", "task": "go on", "completion_mode": "wait" }),
            )],
            vec![says("done"), says("done")],
            acting_turns(1),
        ]
        .concat(),
    )
    .await;
    let conversation = on.conversation(Workspace).await;
    let turn = on.turn_runs(conversation).await;
    on.delegates(turn, "helper", None).await;
    let helper = on.only_session_of("helper").await;
    let deeper = on.only_session_of("deeper").await;
    assert_eq!(on.stored(helper).await, Some(Workspace.into()));
    assert_eq!(on.stored(deeper).await, Some(Workspace.into()));

    // The helper is freer than what its own turn is held to, and hands on
    // only what it is held to.
    on.set(helper, Unrestricted).await;
    on.set(conversation, ASKS_BEFORE_CHANGES).await;
    let turn = on.turn_runs(helper).await;
    let work = crate::work_behind::of_session(&on.state, conversation)
        .await
        .unwrap();
    crate::work_behind::keep(
        &on.state,
        Some(helper),
        crate::work_behind::TURN,
        turn,
        &work,
    )
    .await
    .unwrap();
    on.storage.delete_session(deeper).await.unwrap();
    on.delegates(turn, "deeper", None).await;
    let deeper = on.only_session_of("deeper").await;
    assert_eq!(on.acted_in(deeper), 0);
    assert_eq!(on.stored(deeper).await, Some(ASKS_BEFORE_CHANGES));
}

/// Work handed over the API from a running turn is a helper's like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_delegates_is_held_to_its_senders_conversation() {
    let on = Gateway::new(acting_turns(1)).await;
    let conversation = on.conversation(ASKS_BEFORE_CHANGES).await;
    let turn = on.turn_runs(conversation).await;

    let sent = crate::handlers::agent_messages::send_agent_message(
        State(on.state.clone()),
        crate::error::Json(SendMessageRequest {
            sender_agent_id: "gateway".into(),
            recipient_agent_id: "helper".into(),
            kind: "delegate".into(),
            correlation_id: None,
            topic_id: Some(on.topic),
            sender_turn_id: Some(turn),
            payload: serde_json::json!({ "message": "see to it" }),
        }),
    )
    .await;
    sent.map(drop).expect("the message is taken");
    let helper = tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        loop {
            let sessions = on
                .storage
                .list_sessions_by_agent_id("helper")
                .await
                .unwrap();
            if let [session] = sessions.as_slice() {
                return session.id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a helper's conversation");
    on.finishes(helper, 1).await;

    assert_eq!(on.acted_in(helper), 0);
    assert_eq!(on.stored(helper).await, Some(ASKS_BEFORE_CHANGES));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_an_agent_opens_starts_under_that_agents_preset() {
    let on = Gateway::new(vec![]).await;
    let conversation = on.conversation(ASKS_BEFORE_CHANGES).await;
    let before: Vec<Uuid> = on.sessions().await;
    crate::handlers::conversations::create_conversation(
        State(on.state.clone()),
        on.agent_in(conversation).await,
        None,
    )
    .await
    .map(drop)
    .expect("opened");
    crate::handlers::conversations::create_topic_session(
        State(on.state.clone()),
        on.agent_in(conversation).await,
        crate::error::Path(on.topic),
        None,
    )
    .await
    .map(drop)
    .expect("opened in the topic");
    let mut opened = on.sessions().await;
    opened.retain(|session| !before.contains(session));
    assert_eq!(opened.len(), 2);
    for session in opened {
        assert_eq!(on.stored(session).await, Some(ASKS_BEFORE_CHANGES));
    }

    let before = on.sessions().await;
    crate::handlers::conversations::create_conversation(
        State(on.state.clone()),
        RouteCaller::default(),
        None,
    )
    .await
    .map(drop)
    .expect("opened");
    let mut opened = on.sessions().await;
    opened.retain(|session| !before.contains(session));
    assert_eq!(
        on.stored(opened[0]).await,
        Some(Unrestricted.into()),
        "one the person opens has the default"
    );
}

/// A turn doing work handed on by a stricter one opens conversations no freer
/// than that work, though the conversation it runs in is free by now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_opened_by_a_held_turn_is_no_freer_than_the_turn() {
    use swage_protocol::client::conversation::CreateConversationRequest;
    let on = Gateway::new(vec![]).await;
    let conversation = on.conversation(Unrestricted).await;
    let handed_on = TurnAccess::for_tests(&on.state, conversation, ASKS_BEFORE_CHANGES)
        .hand_on()
        .await;
    let held = || {
        RouteCaller::from(AgentCaller {
            tool: "conversation_turn",
            session_id: conversation,
            agent_id: "gateway".into(),
            turn_id: None,
            access: Some(Arc::new(
                TurnAccess::for_tests(&on.state, conversation, Unrestricted)
                    .under(handed_on.clone()),
            )),
            reply_control: None,
        })
    };
    let before = on.sessions().await;
    crate::handlers::conversations::create_conversation(
        State(on.state.clone()),
        held(),
        Some(crate::error::Json(CreateConversationRequest {
            permission_preset: Some(Unrestricted),
            ..Default::default()
        })),
    )
    .await
    .map(drop)
    .expect_err("freer than the turn that asks");
    assert_eq!(on.sessions().await, before);

    crate::handlers::conversations::create_conversation(State(on.state.clone()), held(), None)
        .await
        .map(drop)
        .expect("opened");
    let mut opened = on.sessions().await;
    opened.retain(|session| !before.contains(session));
    assert_eq!(on.stored(opened[0]).await, Some(ASKS_BEFORE_CHANGES));
}

/// A message an agent sends to a freer conversation is acted on under the
/// agent's preset, whoever chose the conversation's own. The person's next
/// message there has the conversation's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_freer_conversation_brings_its_senders_preset() {
    let on = Gateway::new(acting_turns(3)).await;
    let conversation = on.conversation(ASKS_BEFORE_CHANGES).await;
    let freer = on.conversation(Workspace).await;
    on.person_switches(freer, Unrestricted).await;

    on.sends(on.agent_in(conversation).await, freer).await;
    on.finishes(freer, 1).await;
    assert_eq!(on.acted_in(freer), 0);
    assert_eq!(on.stored(freer).await, Some(Unrestricted.into()));

    // An answer to the work sent by the first conversation is still its work.
    let request = crate::login::request::ask(
        &on.state,
        swage_storage::NewLoginRequest {
            session_id: freer,
            turn_id: Some(on.turns(freer).await[0].id),
            agent_id: "gateway".into(),
            name: "mail".into(),
            purpose: "checking the inbox".into(),
            material_kind: "password".into(),
            username: None,
            site: None,
            schedule_ids: Vec::new(),
            schedule_routing: Vec::new(),
        },
    )
    .await
    .unwrap();
    crate::login::request::decline(&on.state, request.id)
        .await
        .unwrap();
    on.finishes(freer, 2).await;
    assert_eq!(on.acted_in(freer), 0);
    assert_eq!(on.held_turns(freer).await.len(), 2);

    on.sends(RouteCaller::default(), freer).await;
    on.finishes(freer, 3).await;
    assert_eq!(on.acted_in(freer), 1);
}

/// A schedule an agent makes runs under that agent's preset as it is when
/// the schedule fires, in a conversation of its own and in one it continues.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schedule_follows_the_conversation_that_made_it() {
    let on = Gateway::new(acting_turns(3)).await;
    let conversation = on.conversation(Unrestricted).await;
    let freer = on.conversation(Unrestricted).await;
    let fresh = on
        .schedule(
            conversation,
            SessionPolicy::Fresh {
                topic_id: Some(on.topic),
                agent_id: "gateway".into(),
            },
        )
        .await;
    let continuing = on
        .schedule(
            conversation,
            SessionPolicy::Continuation { session_id: freer },
        )
        .await;
    let opened = on.fires(fresh).await;
    on.finishes(opened, 1).await;
    assert_eq!(on.acted_in(opened), 1);

    on.person_switches(conversation, ASKS_BEFORE_CHANGES).await;
    let opened = on.fires(fresh).await;
    on.finishes(opened, 1).await;
    assert_eq!(on.acted_in(opened), 0);
    assert_eq!(on.stored(opened).await, Some(ASKS_BEFORE_CHANGES));

    on.fires(continuing).await;
    on.finishes(freer, 1).await;
    assert_eq!(on.acted_in(freer), 0);
    for schedule in [fresh, continuing] {
        crate::schedule::delete_schedule(&on.state, schedule)
            .await
            .unwrap();
    }
}

/// A schedule restored from a recovery bundle still follows the conversation
/// that made it, restored beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_schedule_follows_the_conversation_that_made_it() {
    let bundle = {
        let on = Gateway::new(vec![]).await;
        let conversation = on.conversation(Unrestricted).await;
        on.schedule(
            conversation,
            SessionPolicy::Fresh {
                topic_id: Some(on.topic),
                agent_id: "gateway".into(),
            },
        )
        .await;
        let exported =
            crate::onboarding::capture_gateway_recovery_export(&on.state, &RouteCaller::default())
                .await
                .unwrap();
        crate::onboarding::get_gateway_recovery_export(&on.state, exported.id)
            .await
            .unwrap()
    };

    let on = Gateway::new(acting_turns(2)).await;
    crate::onboarding::import_gateway_recovery_bundle(&on.state, bundle)
        .await
        .unwrap();
    let conversation = on.only_session_of("gateway").await;
    let schedule = on.state.storage.list_schedules().await.unwrap()[0].id;
    let opened = on.fires(schedule).await;
    on.finishes(opened, 1).await;
    assert_eq!(on.acted_in(opened), 1);

    on.person_switches(conversation, ASKS_BEFORE_CHANGES).await;
    let opened = on.fires(schedule).await;
    on.finishes(opened, 1).await;
    assert_eq!(on.acted_in(opened), 0);
    assert_eq!(on.stored(opened).await, Some(ASKS_BEFORE_CHANGES));
}

impl Gateway {
    /// The agent in `author` saves a workflow whose one worker is told to act.
    async fn saves_workflow(&self, name: &str, source: &str, author: Uuid) -> Uuid {
        crate::service::save_workflow_script(
            &self.state,
            crate::service::WorkflowScriptDraft {
                topic_id: self.topic,
                name: name.into(),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: false,
                authoring_session_id: Some(author),
                limits: self.agent_in(author).await.limits().await,
            },
            "workflow_save",
            Some(author),
        )
        .await
        .expect("saved")
        .script_id
    }

    /// The person starts the workflow. Whether its worker acted, or was made
    /// to wait for their yes.
    async fn workflow_acts(&self, script: Uuid) -> bool {
        let acted = self.acted.lock().unwrap().len();
        let waiting = self.state.storage.list_all_pending().await.unwrap().len();
        crate::workflow::start_saved_run(
            State(self.state.clone()),
            crate::error::Path(script),
            crate::error::Json(swage_protocol::client::workflow::StartWorkflowRunRequest {
                args: serde_json::Value::Null,
                budget: None,
            }),
        )
        .await
        .expect("the run starts");
        tokio::time::timeout(crate::test_support::HANG_BOUND, async {
            loop {
                if self.acted.lock().unwrap().len() > acted {
                    return true;
                }
                if self.state.storage.list_all_pending().await.unwrap().len() > waiting {
                    return false;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the worker acts or asks")
    }
}

/// A workflow an agent saved runs no more freely than that agent's
/// conversation does as the person starts it, whether it is started itself or
/// composed by a workflow of the person's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_workflow_follows_the_conversation_that_saved_it() {
    let on = Gateway::new(acting_turns(4)).await;
    let author = on.conversation(Unrestricted).await;
    let saved = on
        .saves_workflow("acts", "return await agent('Do it.');", author)
        .await;
    let composing = crate::service::create_workflow_script(
        &on.state,
        crate::service::WorkflowScriptDraft {
            topic_id: on.topic,
            name: "composes".into(),
            description: String::new(),
            source: "return await workflow('acts');".into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits: crate::turn::Limits::NONE,
        },
        "operator_http",
        None,
    )
    .await
    .unwrap()
    .script_id;
    assert!(on.workflow_acts(saved).await);
    assert!(on.workflow_acts(composing).await);

    on.person_switches(author, ASKS_BEFORE_CHANGES).await;
    assert!(!on.workflow_acts(saved).await, "started itself");
    assert!(!on.workflow_acts(composing).await, "composed");
}

/// A yes to what an agent's work asked in a freer conversation lets that one
/// thing go ahead: more work the agent sends there is held as the turn that
/// asked was, and the person's own next turn is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_taken_up_after_a_yes_is_still_held_to_who_started_it() {
    let on = Gateway::new(acting_turns(4)).await;
    let starter = on.conversation(ASKS_BEFORE_CHANGES).await;
    let freer = on.conversation(Unrestricted).await;
    on.sends(on.agent_in(starter).await, freer).await;
    on.finishes(freer, 1).await;
    assert_eq!(on.acted_in(freer), 0, "it waits for the yes");
    crate::question::in_words::answer(&on.state, freer, None, "allow", None)
        .await
        .unwrap()
        .expect("the question takes the answer");
    on.finishes(freer, 2).await;
    assert_eq!(on.acted_in(freer), 1, "what they allowed");

    on.sends(on.agent_in(starter).await, freer).await;
    on.finishes(freer, 3).await;
    assert_eq!(on.acted_in(freer), 1, "held as the turn that asked was");

    on.sends(RouteCaller::PERSON, freer).await;
    on.finishes(freer, 4).await;
    assert_eq!(on.acted_in(freer), 2, "the person's own");
}

/// Work outlives the conversation that started it: once that is deleted, the
/// preset recorded with the work is the limit. A record from 0.2.0 or before
/// says only whose the work is, and holds it to that conversation while there
/// is one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_outlives_the_conversation_it_came_from() {
    let on = Gateway::new(vec![]).await;
    let starter = on.conversation(ASKS_BEFORE_CHANGES).await;
    let before = on.conversation(Unrestricted).await;
    let work = crate::work_behind::of_session(&on.state, starter)
        .await
        .unwrap();
    let as_0_2_0_recorded: Behind = serde_json::from_value(serde_json::json!({
        "sessions": [starter, before], "runs": [], "whole": true,
    }))
    .unwrap();
    let limit = async |work: &Behind| limit_of(&on.state, work).await.unwrap();
    assert_eq!(limit(&work).await, Some(ASKS_BEFORE_CHANGES));
    assert_eq!(limit(&as_0_2_0_recorded).await, Some(ASKS_BEFORE_CHANGES));

    on.set(starter, Workspace).await;
    assert_eq!(
        limit(&work).await,
        Some(Workspace.into()),
        "as it stands now"
    );

    on.storage.delete_session(starter).await.unwrap();
    assert_eq!(
        limit(&work).await,
        Some(ASKS_BEFORE_CHANGES),
        "as it was recorded"
    );
    assert_eq!(limit(&as_0_2_0_recorded).await, None);
    assert_eq!(limit(&Behind::NOTHING).await, None, "the person's own");
}

/// Work 0.2.0 recorded has its preset in an event of its own, which the
/// upgrade adds beside it, and is held once the conversation is deleted too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_carried_from_0_2_0_is_held_once_its_conversation_is_deleted() {
    let on = Gateway::new(vec![]).await;
    let starter = on.conversation(ASKS_BEFORE_CHANGES).await;
    let schedule = Uuid::new_v4();
    let recorded = serde_json::json!({ "sessions": [starter], "runs": [], "whole": true });
    let mut added = recorded.clone();
    added["held_by"] = serde_json::json!([{ "session": starter, "preset": "workspace",
                                              "ask_before_changes": true }]);
    added["carried_from"] = "0.2.0".into();
    for metadata in [recorded, added] {
        on.state
            .storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: None,
                entity_kind: "schedule".into(),
                entity_id: schedule.to_string(),
                event_kind: crate::work_behind::EVENT_KIND.into(),
                summary: String::new(),
                metadata,
            })
            .await
            .unwrap();
    }
    on.storage.delete_session(starter).await.unwrap();
    let work = crate::work_behind::kept(&on.state, "schedule", schedule)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        limit_of(&on.state, &work).await.unwrap(),
        Some(ASKS_BEFORE_CHANGES)
    );
}

/// A schedule an agent made on 0.0.8 has the record of that change and,
/// from the upgrade, an event with the agent's preset. The first says whose
/// work it is while the conversation is there; the second holds it afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schedule_carried_from_0_0_8_is_held_once_its_conversation_is_deleted() {
    let on = Gateway::new(vec![]).await;
    let starter = on.conversation(ASKS_BEFORE_CHANGES).await;
    let schedule = on
        .schedule(
            on.conversation(Workspace).await,
            SessionPolicy::Fresh {
                topic_id: Some(on.topic),
                agent_id: "gateway".into(),
            },
        )
        .await;
    let record = |session_id, event_kind: &str, metadata| swage_storage::NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id,
        entity_kind: "schedule".into(),
        entity_id: schedule.to_string(),
        event_kind: event_kind.into(),
        summary: String::new(),
        metadata,
    };
    for event in [
        record(
            Some(starter),
            "configuration_change",
            serde_json::json!({ "action": "create_schedule" }),
        ),
        record(
            None,
            crate::work_behind::EVENT_KIND,
            serde_json::json!({
                "sessions": [], "runs": [], "whole": true, "carried_from": "0.2.0",
                "held_by": [{ "session": starter, "preset": "workspace",
                              "ask_before_changes": true }],
            }),
        ),
    ] {
        on.state.storage.create_audit_event(event).await.unwrap();
    }
    let work = async || {
        let schedule = on
            .state
            .storage
            .get_schedule(schedule)
            .await
            .unwrap()
            .unwrap();
        crate::work_behind::of_schedule(&on.state, &schedule)
            .await
            .unwrap()
    };
    let standing = work().await;
    assert!(standing.sessions.contains(&starter));
    assert_eq!(
        limit_of(&on.state, &standing).await.unwrap(),
        Some(ASKS_BEFORE_CHANGES)
    );
    on.storage.delete_session(starter).await.unwrap();
    assert_eq!(
        limit_of(&on.state, &work().await).await.unwrap(),
        Some(ASKS_BEFORE_CHANGES)
    );
}

impl Gateway {
    /// The conversation of a worker in a workflow run that `dispatching`
    /// started, or the person where there is none.
    async fn worker(&self, dispatching: Option<Uuid>) -> Uuid {
        let run = self
            .state
            .storage
            .create_workflow_run(swage_storage::NewWorkflowRun {
                dispatching_session_id: dispatching,
                ..swage_storage::fixtures::new_workflow_run(self.topic)
            })
            .await
            .unwrap();
        crate::work_behind::keep_as_dispatched(&self.state, &run).await;
        let worker = self
            .storage
            .create_session(NewSession {
                agent_id: "gateway".into(),
                origin: swage_storage::SessionOrigin::WorkflowWorker { run_id: run.id },
                ..swage_storage::fixtures::new_session(self.topic)
            })
            .await
            .unwrap()
            .id;
        ThreadStore::create(
            &*self.storage,
            NewThread {
                session_id: worker,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        self.set(worker, Workspace).await;
        worker
    }

    /// What `session` would do the work of `agent` under.
    async fn held(&self, session: Uuid, agent: Uuid) -> PermissionChoice {
        let session = read_session(&self.state, session).await.unwrap();
        let work = crate::work_behind::of_session(&self.state, agent)
            .await
            .unwrap();
        let own = session.permission_choice();
        let limit = limit_in(&self.state, &session, &work).await.unwrap();
        narrowest(own, limit).unwrap()
    }
}

/// The person's switch of a worker's or a helper's conversation frees it
/// from what started it, and from no other agent that hands it work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switched_helper_is_still_held_for_another_agents_work() {
    let on = Gateway::new(acting_turns(2)).await;
    let starter = on.conversation(Workspace).await;
    let stranger = on.conversation(ASKS_BEFORE_CHANGES).await;
    for dispatching in [Some(starter), None] {
        let worker = on.worker(dispatching).await;
        on.person_switches(worker, Unrestricted).await;
        on.sends(on.agent_in(stranger).await, worker).await;
        on.finishes(worker, 1).await;
        assert_eq!(on.acted_in(worker), 0);
        assert_eq!(on.held(worker, starter).await, {
            if dispatching.is_some() {
                PermissionChoice::from(Unrestricted)
            } else {
                Workspace.into()
            }
        });
    }
}

/// Two helpers of one conversation: the person freed one and tightened the
/// other, which gains nothing by handing work to the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switched_helper_is_still_held_for_its_siblings_work() {
    let on = Gateway::new(acting_turns(2)).await;
    let starter = on.conversation(Workspace).await;
    let turn = on.turn_runs(starter).await;
    on.delegates(turn, "helper", None).await;
    on.delegates(turn, "deeper", None).await;
    let freed = on.only_session_of("helper").await;
    let tightened = on.only_session_of("deeper").await;
    on.person_switches(freed, Unrestricted).await;
    assert_eq!(on.held(freed, starter).await, Unrestricted.into());
    assert_eq!(on.held(freed, tightened).await, Workspace.into());
    on.person_switches(tightened, ASKS_BEFORE_CHANGES).await;
    assert_eq!(on.held(freed, tightened).await, ASKS_BEFORE_CHANGES);
}

/// What a worker starts while it does another agent's work is held to that
/// agent, whoever started the worker's run and whether or not the person has
/// switched the worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_hands_on_the_limit_of_the_turn_it_is_running() {
    let on = Gateway::new(acting_turns(4)).await;
    let starter = on.conversation(Workspace).await;
    let stranger = on.conversation(ASKS_BEFORE_CHANGES).await;
    let work = crate::work_behind::of_session(&on.state, stranger)
        .await
        .unwrap();
    for dispatching in [None, Some(starter)] {
        for switched in [false, true] {
            let worker = on.worker(dispatching).await;
            if switched {
                on.person_switches(worker, Unrestricted).await;
            }
            let turn = on.turn_runs(worker).await;
            crate::work_behind::keep(
                &on.state,
                Some(worker),
                crate::work_behind::TURN,
                turn,
                &work,
            )
            .await
            .unwrap();
            on.delegates(turn, "helper", None).await;
            let helper = on.only_session_of("helper").await;
            assert_eq!(on.acted_in(helper), 0, "{dispatching:?} {switched}");
            assert_eq!(on.stored(helper).await, Some(ASKS_BEFORE_CHANGES));
            on.storage.delete_session(helper).await.unwrap();
        }
    }
}
