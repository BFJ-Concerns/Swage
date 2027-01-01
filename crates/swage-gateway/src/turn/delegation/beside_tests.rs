//! A helper that outlives the reply that sent it: across a restart, a Stop,
//! another message, and in a schedule's run.

use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, Turn, TurnState};
use swage_storage::store::{
    AgentMessageStore, MessageStore, SessionStore, ThreadStore, TopicStore, TurnQueueStore,
    TurnStore,
};
use swage_storage::{MessageOrigin, ScheduleCreator, SessionPolicy, SqliteStorage};

use super::*;
use crate::subscription::SubscriptionState;
use crate::test_support::{HANG_BOUND, SendsAHelper, observe_until, register_test_agent};
use crate::turn::process_turn;

fn gateway(storage: &Arc<SqliteStorage>) -> (AppState, SendsAHelper) {
    let model = SendsAHelper::default();
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(model.clone()),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );
    (state, model)
}

/// A person's conversation whose agent has replied while its helper works.
struct Beside {
    storage: Arc<SqliteStorage>,
    state: AppState,
    model: SendsAHelper,
    session: Uuid,
    thread: Uuid,
}

impl Beside {
    async fn new() -> Self {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        register_test_agent(storage.as_ref(), "agent-b").await;
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(new_session(topic.id))
            .await
            .unwrap()
            .id;
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap()
        .id;
        let (state, model) = gateway(&storage);
        let beside = Self {
            storage,
            state,
            model,
            session,
            thread,
        };
        beside.says("Does the sample fit?").await;
        tokio::time::timeout(HANG_BOUND, beside.model.helper_started.notified())
            .await
            .expect("the helper is at work");
        beside
    }

    async fn says(&self, message: &str) {
        let (events, _rest) = mpsc::unbounded_channel();
        process_turn(
            &self.state,
            self.session,
            Some(self.thread),
            message,
            events,
            Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("the message is answered");
    }

    async fn turns(&self) -> Vec<Turn> {
        self.storage
            .list_turns_by_thread(self.thread)
            .await
            .unwrap()
    }

    /// The conversation's `count` turns, once they have all ended.
    async fn ended(&self, count: usize) -> Vec<Turn> {
        observe_until(async || {
            let turns = self.turns().await;
            (turns.len() == count && turns.iter().all(|turn| turn.state.is_terminal()))
                .then_some(turns)
        })
        .await
        .expect("the conversation's turns end")
    }

    /// The words of its helpers that the conversation holds.
    async fn told(&self) -> Vec<String> {
        self.storage
            .list_messages_by_thread(self.thread)
            .await
            .unwrap()
            .into_iter()
            .filter(|message| message.origin == MessageOrigin::Delegation)
            .map(|message| message.content)
            .collect()
    }

    /// Sends off another helper beside those the agent sent in its first reply.
    async fn sends(
        &self,
        name: Option<&str>,
    ) -> Result<swage_agent::DetachedDelegation, AgentError> {
        self.sends_from(self.turns().await[0].id, name).await
    }

    /// Sends off another helper beside those of the agent's last reply.
    async fn sends_later(
        &self,
        name: Option<&str>,
    ) -> Result<swage_agent::DetachedDelegation, AgentError> {
        self.sends_from(self.turns().await.last().unwrap().id, name)
            .await
    }

    async fn sends_from(
        &self,
        turn: Uuid,
        name: Option<&str>,
    ) -> Result<swage_agent::DetachedDelegation, AgentError> {
        let sent = GatewayDelegationHandler::unlimited_for_tests(self.state.clone())
            .handle_delegation(
                "agent-b",
                "Measure the sample",
                None,
                None,
                None,
                None,
                None,
                name,
                DispatchContextComposition::default(),
                name.unwrap_or("unnamed"),
                None,
                "gateway",
                turn,
                self.storage.general_scope().await.unwrap().id,
                CancellationToken::new(),
                DelegateCompletionMode::Detach,
                false,
            )
            .await?;
        let DelegationOutcome::Detached(helper) = sent else {
            panic!("the helper works beside the agent");
        };
        Ok(helper)
    }

    /// The helper this thread can reach again by `name`.
    async fn knows(&self, name: &str) -> Option<ResolvedNamedChild> {
        resolve_named_child(&self.state, self.session, self.thread, name, "agent-b")
            .await
            .expect("the name can be looked up")
    }

    /// The same, once that helper has let go of its last task.
    async fn knows_at_rest(&self, name: &str) -> Option<ResolvedNamedChild> {
        resolve_named_child(&self.state, self.session, self.thread, name, "agent-b")
            .await
            .ok()
            .flatten()
    }

    /// Lets every helper at work finish.
    async fn work_ends(&self) {
        observe_until(async || {
            // Each of those at work takes one.
            self.model.helper_may_finish.notify_one();
            self.at_work().is_empty().then_some(())
        })
        .await
        .expect("the helpers end");
        // One asked for as the last of them ended would let the next one go.
        let _ = futures::FutureExt::now_or_never(self.model.helper_may_finish.notified());
    }

    /// What the record says became of the helper that `sent_as` sent off.
    async fn outcome(&self, sent_as: Uuid) -> serde_json::Value {
        observe_until(async || {
            self.storage
                .last_helper_result(self.thread, &sent_as.to_string())
                .await
                .unwrap()
        })
        .await
        .expect("the helper has an outcome")
        .payload
    }

    fn at_work(&self) -> Vec<Uuid> {
        self.state
            .active_helpers
            .list_for_session(self.session)
            .into_iter()
            .map(|helper| helper.delegate_message_id)
            .collect()
    }

    /// A helper's result waits to be given.
    async fn keeps_a_result(&self) {
        observe_until(async || {
            let waiting = self.storage.list_waiting_helper_results().await.unwrap();
            (!waiting.is_empty()).then_some(())
        })
        .await
        .expect("the result is kept");
    }

    /// Swage as it is once it has been started again on the same record.
    async fn restarted(self) -> Self {
        let (state, model) = gateway(&self.storage);
        crate::shutdown::recover_orphaned_turns_at_startup(&state)
            .await
            .unwrap();
        crate::turn::deliver_waiting_at_startup(&state)
            .await
            .unwrap();
        Self {
            state,
            model,
            ..self
        }
    }
}

/// A helper that was at work when Swage closed, in good order or not, is
/// answered for at the next start: the agent hears that it was cut off, and
/// can send another.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_cut_off_by_swage_closing_is_told_of_at_the_next_start() {
    for in_good_order in [false, true] {
        let conversation = Beside::new().await;
        let helper = conversation.at_work()[0];
        if in_good_order {
            crate::shutdown::shutdown_active_turns(&conversation.state).await;
            conversation.keeps_a_result().await;
        }
        assert_eq!(conversation.turns().await.len(), 1);

        let conversation = conversation.restarted().await;
        let turns = conversation.ended(2).await;
        assert_eq!(turns[1].state, TurnState::Completed);
        let told = conversation.told().await;
        assert_eq!(told.len(), 1, "{told:?}");
        let outcome = conversation.outcome(helper).await;
        assert_ne!(outcome["stopped"], true, "nobody chose to stop it");
        let why = outcome["error"].as_str().expect("the work was not done");
        assert!(told[0].contains(why), "{told:?}");

        // The agent sent the work off again, and that one finishes.
        conversation.model.helper_may_finish.notify_one();
        let turns = conversation.ended(3).await;
        assert_eq!(
            turns[2].assistant_response.as_deref(),
            Some(SendsAHelper::ANSWER)
        );
    }
}

/// A helper that was given a name keeps it when Swage closes on its work: the
/// agent is told which one was cut off, and asking after it finds that task
/// and not one it did before.
#[tokio::test(flavor = "multi_thread")]
async fn a_named_helper_cut_off_by_swage_closing_is_known_by_its_name() {
    for did_a_task_before in [false, true] {
        let conversation = Beside::new().await;
        if did_a_task_before {
            conversation.sends(Some("left")).await.unwrap();
        }
        conversation.work_ends().await;
        let told_before = 1 + usize::from(did_a_task_before);
        observe_until(async || (conversation.told().await.len() == told_before).then_some(()))
            .await
            .expect("the agent is told of what is done");

        let cut_off = conversation.sends(Some("left")).await.unwrap();
        let conversation = conversation.restarted().await;
        let told = observe_until(async || {
            let told = conversation.told().await;
            (told.len() > told_before).then_some(told)
        })
        .await
        .expect("the agent is told of the helper that was cut off");
        assert!(told[told_before].contains("left"), "{told:?}");
        let known = conversation
            .storage
            .last_helper_result(conversation.thread, "left")
            .await
            .unwrap()
            .expect("the helper is known by its name");
        assert_eq!(known.correlation_id, Some(cut_off.delegate_message_id));
        assert!(known.payload["error"].is_string(), "{known:?}");
    }
}

/// A task that a named helper never got to begin is not answered for with
/// what became of the next one it was given.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_never_begun_is_not_answered_with_what_became_of_the_next() {
    let conversation = Beside::new().await;
    let first = conversation.sends(Some("left")).await.unwrap();
    conversation.work_ends().await;
    observe_until(async || (conversation.told().await.len() == 2).then_some(()))
        .await
        .expect("the agent is told of what is done");

    // As a task stands that Swage closed on before the helper began it.
    let mut task = conversation
        .storage
        .get_agent_message(first.delegate_message_id)
        .await
        .unwrap()
        .unwrap();
    task.payload.as_object_mut().unwrap().remove("_turn_id");
    let never_begun = conversation
        .storage
        .create_agent_message(swage_storage::NewAgentMessage {
            topic_id: task.topic_id,
            lifetime_secs: 86_400,
            sender_agent_id: task.sender_agent_id,
            recipient_agent_id: task.recipient_agent_id,
            kind: task.kind,
            correlation_id: None,
            payload: task.payload,
        })
        .await
        .unwrap()
        .id;
    let cut_off = conversation.sends(Some("left")).await.unwrap();

    let conversation = conversation.restarted().await;
    conversation.outcome(cut_off.delegate_message_id).await;
    assert!(
        conversation
            .storage
            .last_helper_result(conversation.thread, &never_begun.to_string())
            .await
            .unwrap()
            .is_none(),
        "nothing is known of the task that never began"
    );
}

/// A result that comes as Swage closes is kept, and given once by the next
/// start however often it looks.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_that_comes_as_swage_closes_is_given_once_at_the_next_start() {
    let conversation = Beside::new().await;
    conversation
        .state
        .turn_shutdown_started
        .store(true, std::sync::atomic::Ordering::Release);
    conversation.model.helper_may_finish.notify_one();
    conversation.keeps_a_result().await;
    observe_until(async || {
        conversation
            .state
            .active_helpers
            .list_for_session(conversation.session)
            .is_empty()
            .then_some(())
    })
    .await
    .expect("the helper is done");
    assert_eq!(conversation.turns().await.len(), 1);
    assert!(conversation.told().await.is_empty());

    let conversation = conversation.restarted().await;
    let turns = conversation.ended(2).await;
    assert_eq!(
        turns[1].assistant_response.as_deref(),
        Some(SendsAHelper::ANSWER)
    );
    let conversation = conversation.restarted().await;
    assert_eq!(conversation.ended(2).await.len(), 2);
    assert_eq!(conversation.told().await.len(), 1);
    assert!(
        conversation
            .storage
            .list_queued_turn_inputs(conversation.session)
            .await
            .unwrap()
            .is_empty()
    );
}

/// The work a person stopped stays stopped once they have sent something
/// else: a helper of it that ends afterwards starts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_helper_starts_nothing_after_the_persons_next_message() {
    let conversation = Beside::new().await;
    let helper = conversation.at_work()[0];
    crate::turn::cancel_turn(&conversation.state, conversation.session)
        .await
        .unwrap();
    conversation.says("Leave it. What is the time?").await;
    let told = observe_until(async || {
        let told = conversation.told().await;
        (!told.is_empty()).then_some(told)
    })
    .await
    .expect("the conversation says that the helper was stopped");
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(conversation.outcome(helper).await["stopped"], true);
    let turns = conversation.ended(2).await;
    assert_eq!(
        turns[1].user_input.as_deref(),
        Some("Leave it. What is the time?")
    );
    // The person's message sent a helper of its own, which goes on.
    conversation.model.helper_may_finish.notify_one();
    let turns = conversation.ended(3).await;
    assert_eq!(
        turns[2].assistant_response.as_deref(),
        Some(SendsAHelper::ANSWER)
    );
}

/// What a person stopped stays stopped when Swage is opened again: an answer
/// a helper had just brought and a message they had left waiting both wait
/// until they write, and the agent has that answer then.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_person_stopped_stays_stopped_when_swage_opens_again() {
    let conversation = Beside::new().await;
    conversation.sends(Some("left")).await.unwrap();
    let holds = CancellationToken::new();
    conversation
        .state
        .occupy_session(conversation.session, holds)
        .await;
    crate::turn_queue::queue_input(
        &conversation.state,
        conversation.session,
        conversation.thread,
        "And in inches?".to_string().into(),
        None,
    )
    .await
    .unwrap();
    conversation
        .state
        .turn_shutdown_started
        .store(true, std::sync::atomic::Ordering::Release);
    conversation.model.helper_may_finish.notify_one();
    conversation.keeps_a_result().await;
    observe_until(async || (conversation.at_work().len() == 1).then_some(()))
        .await
        .expect("the helper that answered is done");
    crate::turn::cancel_turn(&conversation.state, conversation.session)
        .await
        .unwrap();
    observe_until(async || conversation.at_work().is_empty().then_some(()))
        .await
        .expect("the Stop ends the helper at work");

    let conversation = conversation.restarted().await;
    crate::turn_queue::drain_queues_at_startup(&conversation.state)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(conversation.turns().await.len(), 1, "nothing goes on");

    crate::turn_queue::queue_input(
        &conversation.state,
        conversation.session,
        conversation.thread,
        "Go on then.".to_string().into(),
        None,
    )
    .await
    .unwrap();
    observe_until(async || {
        let turns = conversation.turns().await;
        let asked: String = turns
            .iter()
            .filter_map(|turn| turn.user_input.clone())
            .collect();
        (asked.contains("And in inches?") && asked.contains("Go on then.")).then_some(())
    })
    .await
    .expect("the message that waited is answered once they write");
    let told = observe_until(async || {
        let told = conversation.told().await;
        (told.len() >= 2).then_some(told)
    })
    .await
    .expect("the agent is given what became of each helper");
    let found = told
        .iter()
        .filter(|told| told.contains(SendsAHelper::FOUND))
        .count();
    assert_eq!((told.len(), found), (2, 1), "{told:?}");
}

/// Interrupting a reply to send something else first stops the helpers that
/// reply sent, and says so. One sent earlier works on and is heard from.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_reply_takes_only_its_own_helpers_with_it() {
    let conversation = Beside::new().await;
    let earlier = conversation.at_work();
    let queue = async |message: &str, options| {
        crate::turn_queue::queue_input_with_options(
            &conversation.state,
            conversation.session,
            conversation.thread,
            message.to_string().into(),
            None,
            options,
            crate::turn_queue::QueueAttendance::Attended,
            None,
        )
        .await
        .expect("the message is taken")
    };
    conversation
        .model
        .keeps_replying
        .store(true, std::sync::atomic::Ordering::SeqCst);
    queue("Measure the other one too", None).await;
    tokio::time::timeout(HANG_BOUND, async {
        conversation.model.helper_started.notified().await;
        conversation.model.still_replying.notified().await;
    })
    .await
    .expect("the second helper is at work beside the agent");
    let interrupted = conversation.turns().await[1].id;
    let second = *conversation
        .at_work()
        .iter()
        .find(|helper| !earlier.contains(helper))
        .expect("the second helper is at work");

    conversation
        .model
        .keeps_replying
        .store(false, std::sync::atomic::Ordering::SeqCst);
    queue(
        "Forget the other one",
        Some(swage_storage::QueuedTurnOptions {
            interrupt_turn_id: Some(interrupted),
            ..Default::default()
        }),
    )
    .await;
    let turns = conversation.ended(3).await;
    assert_eq!(turns[1].state, TurnState::Cancelled);
    assert_eq!(turns[2].user_input.as_deref(), Some("Forget the other one"));
    let told = observe_until(async || {
        let told = conversation.told().await;
        (!told.is_empty()).then_some(told)
    })
    .await
    .expect("the conversation says what became of the second helper");
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(conversation.outcome(second).await["stopped"], true);
    assert!(
        conversation.at_work().contains(&earlier[0]),
        "the helper of the first reply works on"
    );

    // It is heard from once, as is each that the agent has sent since.
    let finished = observe_until(async || {
        conversation.model.helper_may_finish.notify_one();
        // In the order a result goes: from the helper to the mailbox, the
        // queue and the turn that is given it.
        let at_work = conversation.at_work();
        let storage = &conversation.storage;
        let waiting = storage.list_waiting_helper_results().await.unwrap();
        let queued = storage.list_queued_turn_inputs(conversation.session).await;
        let given = conversation.turns().await;
        (at_work.is_empty()
            && waiting.is_empty()
            && queued.unwrap().is_empty()
            && given.iter().all(|turn| turn.state.is_terminal()))
        .then_some(())
    })
    .await;
    let told = conversation.told().await;
    assert!(finished.is_some(), "{told:?} {:?}", conversation.at_work());
    assert!(
        told[1..]
            .iter()
            .all(|told| told.contains(SendsAHelper::FOUND)),
        "{told:?}"
    );
    let heard = |told: &&String| told.contains(&earlier[0].to_string());
    assert_eq!(told.iter().filter(heard).count(), 1, "{told:?}");
    let distinct: std::collections::BTreeSet<_> = told.iter().collect();
    assert_eq!(distinct.len(), told.len(), "{told:?}");
}

/// A result never goes ahead of a message the person has waiting: their
/// message is the next turn, and that turn has the result.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_goes_with_the_message_that_waits_and_not_before_it() {
    let conversation = Beside::new().await;
    let holds = CancellationToken::new();
    conversation
        .state
        .occupy_session(conversation.session, holds)
        .await;
    crate::turn_queue::queue_input(
        &conversation.state,
        conversation.session,
        conversation.thread,
        "And in inches?".to_string().into(),
        None,
    )
    .await
    .unwrap();
    conversation.model.helper_may_finish.notify_one();
    observe_until(async || {
        conversation
            .state
            .active_helpers
            .list_for_session(conversation.session)
            .is_empty()
            .then_some(())
    })
    .await
    .expect("the helper is done");
    conversation
        .state
        .vacate_session(conversation.session)
        .await;
    crate::turn_queue::spawn_drain(conversation.state.clone(), conversation.session);
    let turns = conversation.ended(2).await;
    assert_eq!(turns[1].user_input.as_deref(), Some("And in inches?"));
    assert_eq!(
        turns[1].assistant_response.as_deref(),
        Some(SendsAHelper::ANSWER)
    );
    assert_eq!(conversation.told().await.len(), 1);
}

/// A schedule's run gives one answer, so it is not over while a helper it
/// sent off is at work, and the answer has what the helper found.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedules_run_ends_with_what_its_helper_found() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    register_test_agent(storage.as_ref(), "agent-b").await;
    let (state, model) = gateway(&storage);
    let schedule = crate::schedule::create_schedule(
        &state,
        swage_protocol::client::schedule::CreateScheduleRequest {
            message: "Say whether the sample fits.".into(),
            spec: swage_protocol::client::schedule::ScheduleSpec::Interval {
                every: "every 5 minutes".into(),
            },
            session: SessionPolicy::Fresh {
                topic_id: None,
                agent_id: "gateway".into(),
            },
            routing: None,
            gate: None,
            script: None,
        },
        ScheduleCreator::User,
    )
    .await
    .unwrap()
    .id;
    let running = tokio::spawn({
        let state = state.clone();
        async move { crate::schedule::trigger_schedule(&state, schedule).await }
    });
    tokio::time::timeout(HANG_BOUND, model.replied.notified())
        .await
        .expect("the agent has replied");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let under_way = crate::schedule::list_schedule_runs(&state, schedule)
        .await
        .unwrap()
        .runs;
    assert!(under_way[0].completed_at.is_none(), "{under_way:?}");

    model.helper_may_finish.notify_one();
    let run = tokio::time::timeout(HANG_BOUND, running)
        .await
        .expect("the run ends")
        .unwrap()
        .unwrap()
        .run;
    let output = run.output_text.expect("the run has an answer");
    assert!(output.ends_with(SendsAHelper::ANSWER), "{output}");
    let threads = storage
        .list_by_session(run.session_id.unwrap())
        .await
        .unwrap();
    let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
    assert_eq!(turns.len(), 1, "{turns:?}");
}

/// Helpers sent off together are each known by their own name after it, so a
/// later task goes back to the one that is meant.
#[tokio::test(flavor = "multi_thread")]
async fn helpers_sent_off_together_keep_their_names() {
    let conversation = Beside::new().await;
    let names = ["left", "right", "centre", "spare"];
    let sent = futures::future::try_join_all(names.map(|name| conversation.sends(Some(name))))
        .await
        .unwrap();
    let sessions: std::collections::HashSet<_> =
        sent.iter().map(|helper| helper.child_session_id).collect();
    assert_eq!(sessions.len(), names.len(), "each is a helper of its own");
    conversation.work_ends().await;

    for (name, helper) in names.into_iter().zip(&sent) {
        let known = conversation
            .knows(name)
            .await
            .unwrap_or_else(|| panic!("{name} is known"));
        assert_eq!(known.session.id, helper.child_session_id, "{name}");
        assert_eq!(known.thread_id, helper.child_thread_id, "{name}");
    }
}

/// An agent that sent several helpers of one kind can tell whose answer it
/// has, and can ask after any of them once it has finished, however it names
/// the one it means.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_can_tell_its_finished_helpers_apart() {
    let conversation = Beside::new().await;
    let named = conversation.sends(Some("left")).await.unwrap();
    let unnamed = conversation.sends(None).await.unwrap();
    let unwanted = conversation.sends(Some("right")).await.unwrap();

    let base =
        swage_tool::context::MockToolContext::new("gateway", conversation.session.to_string());
    let (events, _rest) = mpsc::unbounded_channel();
    let context =
        crate::tool_executor::GatewayToolContext::new(&base, events, conversation.storage.clone())
            .with_app_state(Some(conversation.state.clone()));
    let wait = async |ids: &[&str]| {
        crate::tool::Tool::execute(
            &crate::tool::delegate_control::DelegateWaitTool,
            serde_json::json!({"ids": ids, "timeout_ms": 60_000}),
            &context,
        )
        .await
        .expect("the wait answers")
    };
    let stop = async |id: &str| {
        crate::tool::Tool::execute(
            &crate::tool::delegate_control::DelegateStopTool,
            serde_json::json!({"id": id}),
            &context,
        )
        .await
    };

    assert_eq!(stop("right").await.unwrap()["stopped"], true);
    conversation.work_ends().await;
    let told = observe_until(async || {
        let told = conversation.told().await;
        (told.len() == 3).then_some(told)
    })
    .await
    .expect("the agent is given what each helper found");
    for which in ["left".to_owned(), unnamed.delegate_message_id.to_string()] {
        assert_eq!(
            told.iter().filter(|told| told.contains(&which)).count(),
            1,
            "{which} in {told:?}"
        );
    }

    for id in [
        "left".to_owned(),
        named.child_session_id.to_string(),
        named.delegate_message_id.to_string(),
    ] {
        let answer = wait(&[id.as_str()]).await;
        assert_eq!(
            answer["not_found"],
            serde_json::Value::Null,
            "{id}: {answer}"
        );
        let helper = &answer["already_delivered"][0];
        assert_eq!(helper["child_name"], "left", "{id}: {answer}");
        assert_eq!(helper["status"], "already_delivered", "{id}: {answer}");
        let stopped = stop(&id).await.expect("a finished helper is known");
        assert_eq!(stopped["already_finished"], true, "{id}: {stopped}");
    }
    // The agent stopped this one itself, so nothing of it was given to it.
    let answer = wait(&["right", "nobody"]).await;
    assert_eq!(
        answer["already_delivered"][0]["delegate_message_id"],
        unwanted.delegate_message_id.to_string(),
        "{answer}"
    );
    assert_eq!(
        answer["already_delivered"][0]["status"], "stopped",
        "{answer}"
    );
    assert_eq!(answer["not_found"], serde_json::json!(["nobody"]));
    assert!(stop("nobody").await.is_err());
}

#[derive(Clone, Copy, Debug)]
enum Adapter {
    Missing,
    CannotPrepare,
    CannotReadReply,
    Serving,
}

#[async_trait::async_trait]
impl swage_provider::EndpointTranslator for Adapter {
    fn label(&self) -> &str {
        "catalogue/acme"
    }

    fn completion_path_hint(&self) -> Option<String> {
        Some("generate".into())
    }

    async fn bind(
        self: Arc<Self>,
    ) -> Result<Arc<dyn swage_provider::EndpointRound>, swage_core::ProviderError> {
        if matches!(*self, Self::Missing) {
            return Err(swage_core::ProviderError::InvalidConfig {
                message: "adapter unavailable".into(),
            });
        }
        Ok(self)
    }
}

#[async_trait::async_trait]
impl swage_provider::EndpointRound for Adapter {
    fn completion_path(&self) -> &str {
        "generate"
    }

    async fn prepare(
        &self,
        _: &str,
        request: &swage_core::CompletionRequest,
    ) -> Result<serde_json::Value, swage_core::ProviderError> {
        if matches!(self, Self::CannotPrepare) {
            return Err(swage_core::ProviderError::InvalidConfig {
                message: "unsupported request".into(),
            });
        }
        let transcript: Vec<_> = request
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect();
        Ok(serde_json::json!({"transcript": transcript}))
    }

    async fn read_reply(
        &self,
        answer: &serde_json::Value,
    ) -> Result<swage_protocol::plugin::provider::ProviderReply, swage_core::ProviderError> {
        if matches!(self, Self::CannotReadReply) {
            return Err(swage_core::ProviderError::ProviderAnomaly(
                "unreadable reply".into(),
            ));
        }
        serde_json::from_value(answer.clone())
            .map_err(|error| swage_core::ProviderError::ProviderAnomaly(error.to_string()))
    }
}

async fn ask_plugin(
    conversation: &Beside,
    adapter: Adapter,
    address: &str,
    retry: bool,
    display_name: Option<&str>,
) -> (Uuid, Result<(), AgentError>) {
    use swage_provider::{
        ProviderConfig, TranslatedProvider,
        retry::{RetryConfig, RetryProvider},
    };
    let translated = TranslatedProvider::new(
        ProviderConfig::keyless("a", address.to_owned()),
        Arc::new(adapter),
    );
    let provider: Arc<dyn swage_provider::LlmProvider> = if retry {
        Arc::new(RetryProvider::new(
            translated,
            RetryConfig {
                max_retries: 0,
                ..Default::default()
            },
        ))
    } else {
        Arc::new(translated)
    };
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "a".into();
    config.models.entries.insert(
        "a".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "p".into(),
            model_id: "a".into(),
            ..Default::default()
        },
    );
    config.providers.entries.insert(
        "p".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Plugin,
            display_name: display_name.map(str::to_owned),
            ..Default::default()
        },
    );
    let turn = conversation
        .storage
        .create_turn(swage_storage::NewTurn {
            thread_id: conversation.thread,
            agent_id: "gateway".into(),
            state: TurnState::Pending,
            user_input: Some("And?".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap()
        .id;
    let execution = swage_agent::context::TurnExecutionContext {
        session_id: conversation.session,
        thread_id: conversation.thread,
        turn_id: turn,
        topic_id: None,
    };
    let results = crate::turn::steering::HelperResults::for_turn(
        &conversation.state,
        &config,
        "gateway".into(),
        Default::default(),
        None,
    );
    let folder = tempfile::tempdir().unwrap();
    let agent = swage_agent::AgentBuilder::new()
        .config(swage_agent::AgentConfig::new("gateway").with_tool_root(
            folder.path(),
            Vec::new(),
            crate::turn::ToolRootSource::ManagedScratch,
        ))
        .provider(provider)
        .storage(conversation.storage.clone())
        .request_inputs(results)
        .build()
        .unwrap();
    let (events, _receiver) = mpsc::unbounded_channel();
    let result = agent
        .process_turn_streaming(
            swage_agent::TurnRequest {
                execution,
                user_message: "And?".into(),
                assembled_context: vec![swage_core::ChatMessage::new(
                    swage_core::Role::User,
                    "And?",
                )],
                compaction_focus: None,
                parent_turn_id: None,
                existing_turn_id: Some(turn),
                effort: None,
                cancellation_token: CancellationToken::new(),
                provider_withdrawal: None,
            },
            events,
        )
        .await;
    (turn, result.map(|_| ()))
}

/// A translator cannot prove what the model read. Only a request that
/// left for the endpoint takes the result out of the mailbox.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_provider_is_sent_a_result_once() {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let (sent, mut requests) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/generate",
        post(move |Json(body): Json<Value>| async move {
            sent.send(body).unwrap();
            Json(json!({
                "output": [{"kind":"text","content":"done"}],
                "finish_reason": "stop",
                "provider_stop_reason": null,
                "usage": null
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    for (retry, final_adapter, display_name, expected_name) in [
        (false, Adapter::Serving, Some("Acme"), "Acme"),
        (true, Adapter::Serving, Some("  Acme "), "Acme"),
        (false, Adapter::Serving, Some(""), "p"),
        (true, Adapter::Serving, Some("  \t "), "p"),
        (true, Adapter::Serving, None, "p"),
        (true, Adapter::CannotReadReply, Some(""), "p"),
    ] {
        let conversation = Beside::new().await;
        conversation
            .state
            .turn_shutdown_started
            .store(true, std::sync::atomic::Ordering::Release);
        conversation.model.helper_may_finish.notify_one();
        conversation.keeps_a_result().await;

        for (adapter, endpoint) in [
            (Adapter::Missing, address.as_str()),
            (Adapter::CannotPrepare, &address),
            (Adapter::Serving, "invalid address"),
            (Adapter::Serving, "http://127.0.0.1:0/"),
        ] {
            let (turn, result) =
                ask_plugin(&conversation, adapter, endpoint, retry, display_name).await;
            assert!(result.is_err(), "{adapter:?} {endpoint}");
            assert!(requests.try_recv().is_err());
            assert!(
                conversation
                    .storage
                    .steering_receipts(&[turn])
                    .await
                    .unwrap()
                    .is_empty(),
                "{adapter:?} {endpoint}"
            );
            assert!(conversation.told().await.is_empty());
            assert_eq!(
                conversation
                    .storage
                    .list_waiting_helper_results()
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }

        let (turn, result) =
            ask_plugin(&conversation, final_adapter, &address, retry, display_name).await;
        match final_adapter {
            Adapter::CannotReadReply => assert!(result.is_err()),
            _ => result.unwrap(),
        }
        let body = requests.try_recv().unwrap().to_string();
        assert_eq!(body.matches(SendsAHelper::FOUND).count(), 1, "{body}");
        assert!(requests.try_recv().is_err());
        assert_eq!(conversation.told().await.len(), 1);
        assert!(
            conversation
                .storage
                .list_waiting_helper_results()
                .await
                .unwrap()
                .is_empty()
        );
        let receipts = conversation
            .storage
            .steering_receipts(&[turn])
            .await
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert!(
            matches!(&receipts[0].request,
                swage_agent::request_input::ReceivedBy::SentToProgram { program, .. } if program == expected_name
            ),
            "{receipts:?}"
        );

        // Another request must not pick up a second copy from the mailbox.
        let (_, next) = ask_plugin(
            &conversation,
            Adapter::Serving,
            &address,
            retry,
            display_name,
        )
        .await;
        next.unwrap();
        let next_body = requests.try_recv().unwrap().to_string();
        assert!(!next_body.contains(SendsAHelper::FOUND), "{next_body}");
        assert!(requests.try_recv().is_err());
    }
    server.abort();
    let _ = server.await;
}

/// Tightening what a conversation may do stops the helpers it sent under the
/// looser permissions, though its agent has finished its reply.
#[tokio::test(flavor = "multi_thread")]
async fn narrower_permissions_stop_a_helper_that_works_on_after_the_reply() {
    use swage_protocol::client::permission::{PermissionPreset, SwitchPermissionPresetRequest};

    let conversation = Beside::new().await;
    conversation
        .storage
        .set_session_permission_preset(
            conversation.session,
            PermissionChoice {
                preset: PermissionPreset::TakesWhatItNeeds,
                ask_before_changes: false,
            },
        )
        .await
        .unwrap();
    let helper = conversation
        .state
        .active_helpers
        .list_for_session(conversation.session)
        .remove(0);
    let switched = crate::permission_preset::switch(
        &conversation.state,
        &crate::config_change::RouteCaller::PERSON,
        conversation.session,
        SwitchPermissionPresetRequest {
            preset: PermissionPreset::Workspace,
            ask_before_changes: None,
        },
    )
    .await;
    assert!(switched.is_ok());

    let told = observe_until(async || {
        let told = conversation.told().await;
        (!told.is_empty()).then_some(told)
    })
    .await
    .expect("the conversation says that the helper was stopped");
    assert_eq!(told.len(), 1, "{told:?}");
    let outcome = conversation.outcome(helper.delegate_message_id).await;
    assert_eq!(outcome["stopped"], true);
    let turn = conversation
        .storage
        .get_turn(helper.child_turn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(turn.state, TurnState::Cancelled);
    assert_eq!(conversation.ended(1).await.len(), 1);
}

/// Each branch of a conversation has its own helpers. A name given in two of
/// them goes back to the one that each of them sent, and both still reach one
/// that was sent before they parted.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_stands_for_the_helper_of_the_branch_that_gave_it() {
    let main = Beside::new().await;
    let shared = main.sends(Some("early")).await.unwrap();
    main.work_ends().await;
    observe_until(async || {
        let told = main.told().await.len();
        let over = main
            .turns()
            .await
            .iter()
            .all(|turn| turn.state.is_terminal());
        let free = !main.state.session_is_occupied(main.session).await;
        (told == 2 && over && free).then_some(())
    })
    .await
    .expect("the agent has what both found");
    let last = main
        .storage
        .list_messages_by_thread(main.thread)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let branch = Beside {
        storage: main.storage.clone(),
        state: main.state.clone(),
        model: main.model.clone(),
        session: main.session,
        thread: main
            .storage
            .create_branch(main.thread, last.id, false)
            .await
            .unwrap()
            .child_thread_id,
    };
    branch.says("And the other one?").await;
    main.says("And this one?").await;

    let own = branch.sends_later(Some("scout")).await.unwrap();
    let mains = main.sends_later(Some("scout")).await.unwrap();
    assert_ne!(own.child_session_id, mains.child_session_id);
    main.work_ends().await;
    for (thread, name, helper) in [
        (&branch, "scout", &own),
        (&main, "scout", &mains),
        (&branch, "early", &shared),
        (&main, "early", &shared),
    ] {
        let known = observe_until(async || thread.knows_at_rest(name).await)
            .await
            .unwrap_or_else(|| panic!("{name} is known"));
        assert_eq!(known.session.id, helper.child_session_id, "{name}");
    }
}

/// A name is good from the moment its helper is sent: Swage closing on the
/// helper's work leaves it known by it. So is a name that 0.5.0 recorded, which
/// kept one helper under each.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_outlives_swage_closing_and_an_upgrade() {
    let conversation = Beside::new().await;
    let helper = conversation.sends(Some("left")).await.unwrap();
    let conversation = conversation.restarted().await;
    let known = conversation.knows("left").await.expect("it is known");
    assert_eq!(known.session.id, helper.child_session_id);

    let as_recorded_before = serde_json::json!({
        "left": {
            "agent_id": "agent-b",
            "session_id": helper.child_session_id,
            "thread_id": helper.child_thread_id,
        }
    });
    conversation
        .storage
        .set_session_metadata_key(
            conversation.session,
            DELEGATED_CHILDREN_METADATA_KEY,
            as_recorded_before,
        )
        .await
        .unwrap();
    let known = conversation.knows("left").await.expect("it is known");
    assert_eq!(known.session.id, helper.child_session_id);
}

/// A helper that is waiting for its turn to work when Swage closes is told of
/// as one at work is: nobody stopped it, and its work can be sent again.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_yet_to_begin_when_swage_closes_is_told_of_as_one_at_work() {
    let conversation = Beside::new().await;
    conversation.state.active_helpers.set_limit(1);
    let at_work = conversation.sends(Some("left")).await.unwrap();
    let waiting = conversation.sends(Some("right")).await.unwrap();
    crate::shutdown::shutdown_active_turns(&conversation.state).await;
    let why = async |helper: &swage_agent::DetachedDelegation| {
        let outcome = conversation.outcome(helper.delegate_message_id).await;
        assert_ne!(outcome["stopped"], true, "{outcome}");
        outcome["error"].as_str().map(str::to_owned)
    };
    let told = why(&waiting).await;
    assert!(told.is_some());
    assert_eq!(told, why(&at_work).await);
}

/// A Stop that Swage closed on before the work had ended still stands: the
/// helper is answered for as stopped, and nothing goes on from it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_that_swage_closes_on_still_stands() {
    let conversation = Beside::new().await;
    let helper = conversation.at_work()[0];
    conversation
        .storage
        .record_conversation_stopped(
            conversation.session,
            crate::turn::STOPPED_BY_PERSON,
            chrono::Utc::now(),
        )
        .await
        .unwrap();

    let conversation = conversation.restarted().await;
    assert_eq!(conversation.outcome(helper).await["stopped"], true);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(conversation.turns().await.len(), 1, "nothing goes on");
}

/// A Stop pressed as a reply ends, or just after, holds the message that waits
/// behind it, as one pressed a moment sooner does. What the person sends next
/// is answered, and the message that waited with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_as_a_reply_ends_holds_the_message_behind_it() {
    for just_after in [false, true] {
        let conversation = Beside::new().await;
        conversation.work_ends().await;
        conversation.ended(2).await;
        let (state, session) = (&conversation.state, conversation.session);
        let queue = async |message: &str| {
            crate::turn_queue::queue_input(
                state,
                session,
                conversation.thread,
                message.to_string().into(),
                None,
            )
            .await
            .unwrap();
        };
        let held = state.turn_ownership.session(session);
        let owner = held
            .claim_when_free(&CancellationToken::new())
            .await
            .unwrap()
            .start(Uuid::new_v4(), CancellationToken::new());
        queue("And in inches?").await;
        assert_eq!(
            owner.conclude(TurnState::Completed).await,
            TurnState::Completed
        );
        if just_after {
            let drain = owner.release(TurnState::Completed).await;
            crate::turn::cancel_turn(state, session).await.unwrap();
            crate::turn_queue::spawn_drain_after(
                state.clone(),
                drain.expect("the reply hands on to the queue"),
            );
        } else {
            crate::turn::cancel_turn(state, session).await.unwrap();
            if let Some(drain) = owner.release(TurnState::Completed).await {
                crate::turn_queue::spawn_drain_after(state.clone(), drain);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(conversation.turns().await.len(), 2, "the message waits");

        queue("Go on then.").await;
        observe_until(async || {
            let asked: String = conversation
                .turns()
                .await
                .into_iter()
                .filter_map(|turn| turn.user_input)
                .collect();
            (asked.contains("And in inches?") && asked.contains("Go on then.")).then_some(())
        })
        .await
        .expect("both are answered once the person writes");
    }
}

/// A message sent after Stop while the stopped or ending reply still holds the
/// conversation runs as soon as that reply lets go — or at once if it let go
/// while the message was being queued — and carries any message held before
/// the Stop. A second Stop pressed after it holds both until another message.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_after_stop_while_the_reply_still_lets_go_is_answered() {
    #[derive(Clone, Copy)]
    enum Case {
        EndingThenRelease,
        RunningConcludeThenRelease,
        RunningReleaseDirectly,
        ReleasedBeforeCommit,
        StoppedAgainBeforeRelease,
    }
    for case in [
        Case::EndingThenRelease,
        Case::RunningConcludeThenRelease,
        Case::RunningReleaseDirectly,
        Case::ReleasedBeforeCommit,
        Case::StoppedAgainBeforeRelease,
    ] {
        let conversation = Beside::new().await;
        conversation.work_ends().await;
        conversation.ended(2).await;
        let (state, session) = (&conversation.state, conversation.session);
        let held = state.turn_ownership.session(session);
        let owner = held
            .claim_when_free(&CancellationToken::new())
            .await
            .unwrap()
            .start(Uuid::new_v4(), CancellationToken::new());
        let holder = owner.id();
        crate::turn_queue::queue_input(
            state,
            session,
            conversation.thread,
            "Held before Stop.".to_string().into(),
            Some(holder),
        )
        .await
        .unwrap();
        if matches!(case, Case::EndingThenRelease) {
            assert_eq!(
                owner.conclude(TurnState::Completed).await,
                TurnState::Completed
            );
        }
        crate::turn::cancel_turn(state, session).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let release_state = if matches!(case, Case::EndingThenRelease) {
            TurnState::Completed
        } else {
            TurnState::Cancelled
        };
        if matches!(case, Case::ReleasedBeforeCommit) {
            assert_eq!(
                owner.conclude(TurnState::Cancelled).await,
                TurnState::Cancelled
            );
            assert!(owner.release(TurnState::Cancelled).await.is_none());
            crate::turn_queue::queue_input(
                state,
                session,
                conversation.thread,
                "Do this instead.".to_string().into(),
                Some(holder),
            )
            .await
            .unwrap();
        } else {
            crate::turn_queue::queue_input(
                state,
                session,
                conversation.thread,
                "Do this instead.".to_string().into(),
                Some(holder),
            )
            .await
            .unwrap();
            if matches!(case, Case::StoppedAgainBeforeRelease) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                crate::turn::cancel_turn(state, session).await.unwrap();
            }
            if matches!(
                case,
                Case::RunningConcludeThenRelease | Case::StoppedAgainBeforeRelease
            ) {
                assert_eq!(
                    owner.conclude(TurnState::Cancelled).await,
                    TurnState::Cancelled
                );
            }
            if let Some(drain) = owner.release(release_state).await {
                crate::turn_queue::spawn_drain_after(state.clone(), drain);
            }
        }

        if matches!(case, Case::StoppedAgainBeforeRelease) {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            assert_eq!(
                conversation.turns().await.len(),
                2,
                "a second Stop holds the message sent before it"
            );
            crate::turn_queue::queue_input(
                state,
                session,
                conversation.thread,
                "Third try.".to_string().into(),
                None,
            )
            .await
            .unwrap();
        }

        observe_until(async || {
            let asked: String = conversation
                .turns()
                .await
                .into_iter()
                .filter_map(|turn| turn.user_input)
                .collect();
            (asked.contains("Held before Stop.") && asked.contains("Do this instead."))
                .then_some(())
        })
        .await
        .expect("the post-Stop message runs and carries what waited ahead of it");
    }
}

/// Stopping one helper by its task still stops it when the store refuses to
/// save the Stop, warns the person with 500, and keeps trying so that once the
/// store takes it, a restart leaves the helper stopped and starts nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_helpers_stop_that_cannot_be_saved_says_so_and_stands_after_recovery() {
    use tower::ServiceExt;
    for waiting_to_begin in [false, true] {
        let conversation = Beside::new().await;
        let (target_session, target_turn, target_msg) = if waiting_to_begin {
            conversation.state.active_helpers.set_limit(1);
            let queued = conversation.sends(Some("queued")).await.unwrap();
            (
                queued.child_session_id,
                queued.child_turn_id,
                queued.delegate_message_id,
            )
        } else {
            let listed = conversation
                .state
                .active_helpers
                .list_for_session(conversation.session);
            assert_eq!(listed.len(), 1);
            (
                listed[0].child_session_id,
                listed[0].child_turn_id,
                listed[0].delegate_message_id,
            )
        };

        let deny_writes = [
            "CREATE TEMP TRIGGER block_audit BEFORE INSERT ON audit_events \
             BEGIN SELECT RAISE(ABORT, 'store read-only'); END;",
            "CREATE TEMP TRIGGER block_turns BEFORE UPDATE ON turns \
             BEGIN SELECT RAISE(ABORT, 'store read-only'); END;",
            "CREATE TEMP TRIGGER block_messages BEFORE INSERT ON agent_messages \
             BEGIN SELECT RAISE(ABORT, 'store read-only'); END;",
        ];
        conversation
            .storage
            .with_conn(|conn| {
                for sql in deny_writes {
                    conn.execute_batch(sql)?;
                }
                Ok(())
            })
            .await
            .unwrap();

        let response = crate::server::build_router(conversation.state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/conversations/{target_session}/cancel?turn_id={target_turn}"
                    ))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let told = String::from_utf8_lossy(&body);
        assert!(told.contains("could not save"), "{told}");

        // Restore writeability; the background retry saves the Stop.
        conversation
            .storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "DROP TRIGGER block_audit; \
                     DROP TRIGGER block_turns; \
                     DROP TRIGGER block_messages;",
                )
            })
            .await
            .unwrap();

        observe_until(async || {
            let events = swage_storage::store::AuditStore::list_audit_events_filtered(
                conversation.storage.as_ref(),
                swage_storage::AuditEventFilter {
                    entity_kind: Some("turn".into()),
                    entity_id: Some(target_turn.to_string()),
                    event_kind: Some(swage_storage::TURN_STOP_REQUESTED.into()),
                    limit: 1,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            (!events.is_empty()).then_some(())
        })
        .await
        .expect("the task Stop is saved once the store accepts writes");

        // Reopen Swage: the stopped helper is recorded as stopped and does not
        // start the parent agent again.
        let conversation = conversation.restarted().await;
        assert_eq!(conversation.outcome(target_msg).await["stopped"], true);
        if !waiting_to_begin {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            assert_eq!(
                conversation.turns().await.len(),
                1,
                "the stopped helper does not start its agent again"
            );
        }
    }
}

/// Stopping a single helper task (through the helper's own Stop route or
/// `stop_helper_turn`) still lets a message the person sends afterwards to
/// that helper's conversation run, whether the stopped task is still running,
/// already ending, or just released.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_to_a_helper_after_a_task_stop_is_answered() {
    use tower::ServiceExt;

    // 1. Live helper stopped by its own Stop route, and by `stop_helper_turn`.
    for via_route in [true, false] {
        let conversation = Beside::new().await;
        let listed = conversation
            .state
            .active_helpers
            .list_for_session(conversation.session);
        assert_eq!(listed.len(), 1);
        let helper = listed[0].clone();
        if via_route {
            let response = crate::server::build_router(conversation.state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/api/conversations/{}/cancel?turn_id={}",
                            helper.child_session_id, helper.child_turn_id
                        ))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);
        } else {
            let _ = crate::turn::stop_helper_turn(
                &conversation.state,
                &helper,
                crate::turn::STOPPED_BY_PERSON.into(),
                chrono::Utc::now(),
            )
            .await;
        }
        let holder = conversation
            .state
            .turn_ownership
            .session(helper.child_session_id)
            .holder()
            .await;
        crate::turn_queue::queue_input(
            &conversation.state,
            helper.child_session_id,
            helper.child_thread_id,
            "Do this instead.".to_string().into(),
            holder,
        )
        .await
        .unwrap();
        // Let the helper's follow-up turn finish without waiting for the
        // helper barrier used by its first task.
        conversation.model.helper_may_finish.notify_waiters();
        observe_until(async || {
            let turns = conversation
                .storage
                .list_turns_by_thread(helper.child_thread_id)
                .await
                .unwrap();
            let waiting = conversation
                .storage
                .list_queued_turn_inputs(helper.child_session_id)
                .await
                .unwrap();
            (turns.len() == 2
                && turns[1].user_input.as_deref() == Some("Do this instead.")
                && waiting.is_empty())
            .then_some(())
        })
        .await
        .expect("the post-Stop message to the helper is answered");
    }

    // 2. Claimed turn stopped via `/cancel?turn_id=` while Running, while
    // already concluded, or released right before the post-Stop arrival commits.
    #[derive(Clone, Copy)]
    enum Phase {
        Running,
        Concluded,
        ReleasedBeforeCommit,
    }
    for phase in [
        Phase::Running,
        Phase::Concluded,
        Phase::ReleasedBeforeCommit,
    ] {
        let conversation = Beside::new().await;
        conversation.work_ends().await;
        conversation.ended(2).await;
        let (state, session) = (&conversation.state, conversation.session);
        let held = state.turn_ownership.session(session);
        let owner = held
            .claim_when_free(&CancellationToken::new())
            .await
            .unwrap()
            .start(Uuid::new_v4(), CancellationToken::new());
        let holder = owner.id();
        crate::turn_queue::queue_input(
            state,
            session,
            conversation.thread,
            "Held before task Stop.".to_string().into(),
            Some(holder),
        )
        .await
        .unwrap();
        let response = crate::server::build_router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/conversations/{session}/cancel?turn_id={holder}"
                    ))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        match phase {
            Phase::Running => {
                crate::turn_queue::queue_input(
                    state,
                    session,
                    conversation.thread,
                    "Do this instead.".to_string().into(),
                    Some(holder),
                )
                .await
                .unwrap();
                if let Some(drain) = owner.release(TurnState::Cancelled).await {
                    crate::turn_queue::spawn_drain_after(state.clone(), drain);
                }
            }
            Phase::Concluded => {
                assert_eq!(
                    owner.conclude(TurnState::Cancelled).await,
                    TurnState::Cancelled
                );
                crate::turn_queue::queue_input(
                    state,
                    session,
                    conversation.thread,
                    "Do this instead.".to_string().into(),
                    Some(holder),
                )
                .await
                .unwrap();
                if let Some(drain) = owner.release(TurnState::Cancelled).await {
                    crate::turn_queue::spawn_drain_after(state.clone(), drain);
                }
            }
            Phase::ReleasedBeforeCommit => {
                assert_eq!(
                    owner.conclude(TurnState::Cancelled).await,
                    TurnState::Cancelled
                );
                assert!(owner.release(TurnState::Cancelled).await.is_none());
                crate::turn_queue::queue_input(
                    state,
                    session,
                    conversation.thread,
                    "Do this instead.".to_string().into(),
                    Some(holder),
                )
                .await
                .unwrap();
            }
        }

        observe_until(async || {
            let asked: String = conversation
                .turns()
                .await
                .into_iter()
                .filter_map(|turn| turn.user_input)
                .collect();
            (asked.contains("Held before task Stop.") && asked.contains("Do this instead."))
                .then_some(())
        })
        .await
        .expect("the post-Stop message runs after a single-task Stop");
    }
}

/// A message waiting in a helper's conversation when the person stops that
/// helper — through its own conversation Stop, its per-task Stop, the parent
/// conversation's Stop, or `stop_helper_turn` — stays waiting after Swage
/// restarts, and runs only once the person writes again.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_message_in_a_helpers_conversation_waits_through_restart_after_stop() {
    use tower::ServiceExt;

    #[derive(Clone, Copy, Debug)]
    enum How {
        HelperConversationRoute,
        HelperTaskRoute,
        ParentConversationRoute,
        StopHelperTurn,
    }
    for how in [
        How::HelperConversationRoute,
        How::HelperTaskRoute,
        How::ParentConversationRoute,
        How::StopHelperTurn,
    ] {
        let conversation = Beside::new().await;
        let listed = conversation
            .state
            .active_helpers
            .list_for_session(conversation.session);
        assert_eq!(listed.len(), 1);
        let helper = listed[0].clone();

        crate::turn_queue::queue_input(
            &conversation.state,
            helper.child_session_id,
            helper.child_thread_id,
            "Also weigh it.".to_string().into(),
            Some(helper.child_turn_id),
        )
        .await
        .unwrap();

        match how {
            How::HelperConversationRoute => {
                let response = crate::server::build_router(conversation.state.clone())
                    .oneshot(
                        axum::http::Request::builder()
                            .method("POST")
                            .uri(format!(
                                "/api/conversations/{}/cancel",
                                helper.child_session_id
                            ))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);
            }
            How::HelperTaskRoute => {
                let response = crate::server::build_router(conversation.state.clone())
                    .oneshot(
                        axum::http::Request::builder()
                            .method("POST")
                            .uri(format!(
                                "/api/conversations/{}/cancel?turn_id={}",
                                helper.child_session_id, helper.child_turn_id
                            ))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);
            }
            How::ParentConversationRoute => {
                let response = crate::server::build_router(conversation.state.clone())
                    .oneshot(
                        axum::http::Request::builder()
                            .method("POST")
                            .uri(format!(
                                "/api/conversations/{}/cancel",
                                conversation.session
                            ))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::NO_CONTENT);
            }
            How::StopHelperTurn => {
                assert!(
                    crate::turn::stop_helper_turn(
                        &conversation.state,
                        &helper,
                        crate::turn::STOPPED_BY_PERSON.into(),
                        chrono::Utc::now(),
                    )
                    .await
                );
            }
        }

        // Wait for the stopped helper turn to settle as Cancelled.
        observe_until(async || {
            let turn = conversation
                .storage
                .get_turn(helper.child_turn_id)
                .await
                .unwrap()?;
            (turn.state == TurnState::Cancelled).then_some(())
        })
        .await
        .unwrap_or_else(|| panic!("{how:?}: helper turn settles as Cancelled"));

        assert!(
            !conversation
                .storage
                .sessions_with_queue_to_run()
                .await
                .unwrap()
                .contains(&helper.child_session_id),
            "{how:?}: helper conversation must not be scheduled to run after Stop"
        );

        let restarted = conversation.restarted().await;
        crate::turn_queue::drain_queues_at_startup(&restarted.state)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;

        let turns = restarted
            .storage
            .list_turns_by_thread(helper.child_thread_id)
            .await
            .unwrap();
        let waiting = restarted
            .storage
            .list_queued_turn_inputs(helper.child_session_id)
            .await
            .unwrap();
        assert_eq!(
            turns.len(),
            1,
            "{how:?}: waiting message must not start helper on restart"
        );
        assert_eq!(
            waiting.len(),
            1,
            "{how:?}: waiting message must stay queued across restart"
        );

        // Sending another message after restart runs both together.
        restarted.model.helper_may_finish.notify_waiters();
        crate::turn_queue::queue_input(
            &restarted.state,
            helper.child_session_id,
            helper.child_thread_id,
            "Now weigh it.".to_string().into(),
            None,
        )
        .await
        .unwrap();
        observe_until(async || {
            let turns = restarted
                .storage
                .list_turns_by_thread(helper.child_thread_id)
                .await
                .unwrap();
            let waiting = restarted
                .storage
                .list_queued_turn_inputs(helper.child_session_id)
                .await
                .unwrap();
            (turns.len() == 2
                && turns[1].user_input.as_deref().is_some_and(|text| {
                    text.contains("Also weigh it.") && text.contains("Now weigh it.")
                })
                && waiting.is_empty())
            .then_some(())
        })
        .await
        .unwrap_or_else(|| panic!("{how:?}: post-restart message runs the held one with it"));
    }
}

/// Real cancellation and SQLite restart across a direct helper (control), a
/// waited-for child (`completion_mode: "wait"`), and a nested child (stopped
/// both from the top conversation and from the intermediate task, beside an
/// independent sibling helper). Each stopped helper keeps its waiting input
/// through reopening and releases it once on the person's next message; the
/// sibling helper is unaffected.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_message_in_a_waited_or_nested_helper_waits_through_restart_after_stop() {
    use tower::ServiceExt;

    #[derive(Clone, Copy, Debug)]
    enum Case {
        DirectControl,
        WaitedForChild,
        NestedStopTop,
        NestedStopIntermediate,
    }

    for case in [
        Case::DirectControl,
        Case::WaitedForChild,
        Case::NestedStopTop,
        Case::NestedStopIntermediate,
    ] {
        let (
            conversation,
            target_session,
            target_thread,
            target_turn,
            stop_uri,
            sibling,
            parent_task,
        ) = match case {
            Case::DirectControl => {
                let conversation = Beside::new().await;
                let helper = conversation
                    .state
                    .active_helpers
                    .list_for_session(conversation.session)
                    .remove(0);
                let stop_uri = format!("/api/conversations/{}/cancel", conversation.session);
                (
                    conversation,
                    helper.child_session_id,
                    helper.child_thread_id,
                    helper.child_turn_id,
                    stop_uri,
                    None,
                    None,
                )
            }
            Case::WaitedForChild => {
                let storage = Arc::new(SqliteStorage::in_memory().unwrap());
                register_test_agent(storage.as_ref(), "agent-b").await;
                let topic = storage.general_scope().await.unwrap();
                let session = storage
                    .create_session(new_session(topic.id))
                    .await
                    .unwrap()
                    .id;
                let thread = ThreadStore::create(
                    storage.as_ref(),
                    NewThread {
                        session_id: session,
                        agent_id: "gateway".into(),
                    },
                )
                .await
                .unwrap()
                .id;
                let (state, model) = gateway(&storage);
                model
                    .waits_for_helper
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let conversation = Beside {
                    storage,
                    state: state.clone(),
                    model: model.clone(),
                    session,
                    thread,
                };
                let task = tokio::spawn(async move {
                    let (events, _rest) = mpsc::unbounded_channel();
                    let _ = process_turn(
                        &state,
                        session,
                        Some(thread),
                        "Does the sample fit?",
                        events,
                        Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
                        None,
                    )
                    .await;
                });
                tokio::time::timeout(HANG_BOUND, model.helper_started.notified())
                    .await
                    .expect("waited-for helper started");
                let held = observe_until(async || {
                    conversation
                        .state
                        .turn_ownership
                        .held()
                        .await
                        .into_iter()
                        .find(|h| h.session_id != session)
                })
                .await
                .expect("waited-for helper holds its own session");
                assert!(
                    conversation.at_work().is_empty(),
                    "waited-for child is not in active_helpers"
                );
                let child_turn = conversation
                    .storage
                    .get_turn(held.turn_id)
                    .await
                    .unwrap()
                    .unwrap();
                let stop_uri = format!("/api/conversations/{session}/cancel");
                (
                    conversation,
                    held.session_id,
                    child_turn.thread_id,
                    held.turn_id,
                    stop_uri,
                    None,
                    Some(task),
                )
            }
            Case::NestedStopTop | Case::NestedStopIntermediate => {
                let conversation = Beside::new().await;
                let mid = conversation
                    .state
                    .active_helpers
                    .list_for_session(conversation.session)
                    .remove(0);
                let sibling = if matches!(case, Case::NestedStopIntermediate) {
                    let sib = conversation.sends(Some("sibling")).await.unwrap();
                    tokio::time::timeout(HANG_BOUND, conversation.model.helper_started.notified())
                        .await
                        .expect("sibling helper started");
                    Some(sib)
                } else {
                    None
                };
                let mid_held = observe_until(async || {
                    conversation
                        .state
                        .turn_ownership
                        .held()
                        .await
                        .into_iter()
                        .find(|h| h.turn_id == mid.child_turn_id)
                })
                .await
                .expect("intermediate helper holds its session");
                let topic_id = conversation.storage.general_scope().await.unwrap().id;
                let DelegationOutcome::Detached(nested) =
                    GatewayDelegationHandler::unlimited_for_tests(conversation.state.clone())
                        .handle_delegation(
                            "agent-b",
                            "Measure the sample",
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            DispatchContextComposition::default(),
                            "nested",
                            None,
                            "agent-b",
                            mid.child_turn_id,
                            topic_id,
                            mid_held.token,
                            DelegateCompletionMode::Detach,
                            false,
                        )
                        .await
                        .unwrap()
                else {
                    panic!("nested helper works detached");
                };
                tokio::time::timeout(HANG_BOUND, conversation.model.helper_started.notified())
                    .await
                    .expect("nested helper started");
                let stop_uri = match case {
                    Case::NestedStopTop => {
                        format!("/api/conversations/{}/cancel", conversation.session)
                    }
                    Case::NestedStopIntermediate => format!(
                        "/api/conversations/{}/cancel?turn_id={}",
                        mid.child_session_id, mid.child_turn_id
                    ),
                    _ => unreachable!(),
                };
                (
                    conversation,
                    nested.child_session_id,
                    nested.child_thread_id,
                    nested.child_turn_id,
                    stop_uri,
                    sibling,
                    None,
                )
            }
        };

        crate::turn_queue::queue_input(
            &conversation.state,
            target_session,
            target_thread,
            "Also weigh it.".to_string().into(),
            Some(target_turn),
        )
        .await
        .unwrap();
        if let Some(sib) = &sibling {
            crate::turn_queue::queue_input(
                &conversation.state,
                sib.child_session_id,
                sib.child_thread_id,
                "Carry on sibling.".to_string().into(),
                Some(sib.child_turn_id),
            )
            .await
            .unwrap();
        }

        let response = crate::server::build_router(conversation.state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(&stop_uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::NO_CONTENT,
            "{case:?}"
        );
        if let Some(task) = parent_task {
            tokio::time::timeout(HANG_BOUND, task)
                .await
                .expect("waited parent ends after Stop")
                .unwrap();
        }

        observe_until(async || {
            let turn = conversation.storage.get_turn(target_turn).await.unwrap()?;
            (turn.state == TurnState::Cancelled).then_some(())
        })
        .await
        .unwrap_or_else(|| panic!("{case:?}: target helper settles as Cancelled"));

        assert!(
            !conversation
                .storage
                .sessions_with_queue_to_run()
                .await
                .unwrap()
                .contains(&target_session),
            "{case:?}: stopped helper must not be scheduled to run"
        );

        // If an independent sibling branch exists, letting it finish drains its
        // own waiting message unaffected by the Stop on the intermediate task.
        if let Some(sib) = &sibling {
            observe_until(async || {
                conversation.model.helper_may_finish.notify_one();
                let turns = conversation
                    .storage
                    .list_turns_by_thread(sib.child_thread_id)
                    .await
                    .unwrap();
                let waiting = conversation
                    .storage
                    .list_queued_turn_inputs(sib.child_session_id)
                    .await
                    .unwrap();
                (turns.len() == 2
                    && turns[0].state == TurnState::Completed
                    && turns[1].state == TurnState::Completed
                    && turns[1].user_input.as_deref() == Some("Carry on sibling.")
                    && waiting.is_empty())
                .then_some(())
            })
            .await
            .expect("independent sibling branch completes and drains its own queue");
        }

        let restarted = conversation.restarted().await;
        crate::turn_queue::drain_queues_at_startup(&restarted.state)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;

        let turns = restarted
            .storage
            .list_turns_by_thread(target_thread)
            .await
            .unwrap();
        let waiting = restarted
            .storage
            .list_queued_turn_inputs(target_session)
            .await
            .unwrap();
        assert_eq!(
            turns.len(),
            1,
            "{case:?}: waiting input must not start a turn on reopening"
        );
        assert_eq!(
            waiting.len(),
            1,
            "{case:?}: waiting input must be retained across reopening"
        );
        assert_eq!(waiting[0].content, "Also weigh it.");

        // Sending the person's next message releases the held input once.
        crate::turn_queue::queue_input(
            &restarted.state,
            target_session,
            target_thread,
            "Now weigh it.".to_string().into(),
            None,
        )
        .await
        .unwrap();
        observe_until(async || {
            restarted.model.helper_may_finish.notify_one();
            let turns = restarted
                .storage
                .list_turns_by_thread(target_thread)
                .await
                .unwrap();
            let waiting = restarted
                .storage
                .list_queued_turn_inputs(target_session)
                .await
                .unwrap();
            (turns.len() == 2
                && turns[1].state == TurnState::Completed
                && turns[1].user_input.as_deref().is_some_and(|text| {
                    text.contains("Also weigh it.") && text.contains("Now weigh it.")
                })
                && waiting.is_empty())
            .then_some(())
        })
        .await
        .unwrap_or_else(|| panic!("{case:?}: next message releases held input once"));
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            restarted
                .storage
                .list_turns_by_thread(target_thread)
                .await
                .unwrap()
                .len(),
            2,
            "{case:?}: held input is released once and starts no third turn"
        );
    }
}

/// `delegate_stop` reports an error rather than unconditional success when the
/// Stop record cannot be saved, while keeping background retries so the Stop
/// lands once the store accepts writes again.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegate_stop_that_cannot_be_saved_says_so_and_retries() {
    let conversation = Beside::new().await;
    let helper = conversation
        .state
        .active_helpers
        .list_for_session(conversation.session)
        .remove(0);

    conversation
        .storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER block_delegate_stop_audit BEFORE INSERT ON audit_events \
                 WHEN NEW.event_kind = 'stop_requested' \
                 BEGIN SELECT RAISE(ABORT, 'store busy'); END;",
            )
        })
        .await
        .unwrap();

    let base =
        swage_tool::context::MockToolContext::new("gateway", conversation.session.to_string());
    let (events, _rest) = mpsc::unbounded_channel();
    let context =
        crate::tool_executor::GatewayToolContext::new(&base, events, conversation.storage.clone())
            .with_app_state(Some(conversation.state.clone()));

    let err = crate::tool::Tool::execute(
        &crate::tool::delegate_control::DelegateStopTool,
        serde_json::json!({"id": helper.delegate_message_id.to_string()}),
        &context,
    )
    .await
    .expect_err("an unsaved delegate_stop reports failure");
    assert!(
        err.to_string().contains("could not save"),
        "error should explain persistence failure: {err}"
    );

    conversation
        .storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER block_delegate_stop_audit;"))
        .await
        .unwrap();

    observe_until(async || {
        let events = swage_storage::store::AuditStore::list_audit_events_filtered(
            conversation.storage.as_ref(),
            swage_storage::AuditEventFilter {
                entity_kind: Some("turn".into()),
                entity_id: Some(helper.child_turn_id.to_string()),
                event_kind: Some(swage_storage::TURN_STOP_REQUESTED.into()),
                limit: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (!events.is_empty()).then_some(())
    })
    .await
    .expect("background retry saves the Stop record once writes succeed");
}
