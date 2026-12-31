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
                self.turns().await[0].id,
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
    assert_eq!(conversation.at_work().len(), 1);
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
        let known = resolve_named_child(&conversation.state, conversation.session, name, "agent-b")
            .await
            .unwrap()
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
