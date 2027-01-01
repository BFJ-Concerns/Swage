use std::sync::{Arc, Mutex};
use std::time::Duration;

use swage_storage::{NewWorkflowJournalIntent, SqliteStorage, TopicStore, WorkflowStore};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{Answering, ReplayOrder};
use crate::workflow::host::{ChannelWorkflowHost, HostCommand, HostCommandAdmission};
use crate::workflow::parking::RunParking;

async fn fire(order: &ReplayOrder, seq: u64) {
    order.ask(seq);
    assert!(order.fire(seq, &CancellationToken::new()).await);
}

/// A run never stands still for an answer its script no longer asks for,
/// however that came about: the answers it does ask for reach it.
#[tokio::test(start_paused = true)]
async fn an_answer_does_not_wait_for_ever_for_one_never_asked_for() {
    let order = ReplayOrder::first_heard([1, 0].into(), &Default::default());

    tokio::time::timeout(Duration::from_secs(300), fire(&order, 0))
        .await
        .expect("the answer goes to the script");
}

/// The first task to time out may be a new timer or the last recorded
/// one. Neither can pass a requested answer whose task has yet to run.
#[tokio::test(start_paused = true)]
async fn skipping_an_unasked_call_keeps_recorded_answers_ahead_of_a_new_timer() {
    let (tx, mut commands) = mpsc::unbounded_channel();
    let admission = Arc::new(Mutex::new(HostCommandAdmission::default()));
    let order = Arc::new(ReplayOrder::first_heard(
        [4, 2, 3, 1].into(),
        &admission.lock().unwrap(),
    ));
    let parking = RunParking::new(admission.clone(), CancellationToken::new(), order.clone());
    let host = ChannelWorkflowHost {
        tx,
        admission,
        live_budget: Default::default(),
    };
    order.ask(2);
    let new = fire(&order, 0);
    let last = fire(&order, 1);
    tokio::pin!(new, last);
    tokio::select! {
        biased;
        () = &mut new => panic!("a new firing overtook the recorded answers"),
        () = &mut last => panic!("the last recorded answer came first"),
        () = tokio::time::sleep(Duration::from_secs(120)) => {}
    }
    fire(&order, 2).await;
    // Hearing 2 leads the script to ask for 3. Only 4 is omitted.
    let (reply, _answer) = oneshot::channel();
    host.send(HostCommand::Timer {
        ms: 10,
        timer_id: 3,
        cancellation: CancellationToken::new(),
        reply,
    })
    .unwrap();
    order.heard(2, None).await;
    // Neither the queue nor the wait to arm this timer has a deadline.
    for in_hand in [false, true] {
        if in_hand {
            commands.try_recv().expect("take the queued timer");
        }
        tokio::select! {
            biased;
            () = &mut new => panic!("a new firing overtook a submitted timer"),
            () = &mut last => panic!("the last answer overtook a submitted timer"),
            () = tokio::time::sleep(Duration::from_secs(120)) => {}
        }
    }
    order.ask(3);
    parking.reached(4, &commands);
    tokio::select! {
        biased;
        () = &mut new => panic!("a new firing came before 3"),
        () = &mut last => panic!("the last recorded answer came before 3"),
        () = fire(&order, 3) => {}
    }
    order.heard(3, None).await;
    tokio::select! {
        biased;
        () = &mut new => panic!("a new firing came before 1"),
        () = &mut last => {}
    }
    order.heard(1, None).await;
    new.await;
}

/// While the script goes on asking, an answer keeps its place, however long
/// the whole of it takes.
#[tokio::test(start_paused = true)]
async fn an_answer_waits_while_the_script_goes_on_asking() {
    let order = ReplayOrder::first_heard((1..=10).chain([0]).collect(), &Default::default());
    let last = fire(&order, 0);
    tokio::pin!(last);

    for seq in 1..=10 {
        tokio::select! {
            biased;
            () = &mut last => panic!("heard before {seq}"),
            () = tokio::time::sleep(Duration::from_secs(20)) => {}
        }
        fire(&order, seq).await;
        order.heard(seq, None).await;
    }
    last.await;
}

/// What one answer leads the script to ask for takes its positions before
/// the next answer comes, however the two were ready.
#[tokio::test(start_paused = true)]
async fn an_answer_waits_until_the_script_is_done_with_the_one_before() {
    let (engine, idle) = watch::channel(false);
    let order = ReplayOrder::first_heard(
        [0].into(),
        &HostCommandAdmission {
            script_idle: Some(idle),
            ..Default::default()
        },
    );
    assert_eq!(order.take_turn_at_once(0), Some(true));

    let next = fire(&order, 1);
    let hearing = CancellationToken::new();
    let taken = order.heard(0, Some(hearing.clone()));
    tokio::pin!(next, taken);
    tokio::select! {
        biased;
        () = &mut next => panic!("heard while the script was at the first"),
        () = &mut taken => panic!("done while the engine was busy"),
        () = tokio::time::sleep(Duration::from_secs(20)) => {}
    }
    // Even a delayed hand-off longer than the time allowed to think
    // must not be interrupted by a later answer or a question poll.
    order.ask(2);
    tokio::select! {
        biased;
        () = &mut next => panic!("heard before the first was taken"),
        () = &mut taken => panic!("reported taken before hand-off"),
        () = tokio::time::sleep(Duration::from_secs(40)) => {}
    }
    hearing.cancel();
    engine.send_replace(true);
    taken.await;
    next.await;
}

/// Results are entered in the journal before the script hears of them. As
/// each answer is given, the journal has all the script has heard before what
/// it has yet to hear, so a run stopped at any moment is taken up again in
/// the order it knew.
#[tokio::test(flavor = "multi_thread")]
async fn the_journal_has_what_the_script_heard_before_what_it_has_not() {
    const TIMER: u64 = 0;
    const IN_HAND: u64 = 3;
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    for heard in [
        [0, 1, 2, 3],
        [0, 3, 2, 1],
        [1, 0, 3, 2],
        [2, 0, 1, 3],
        [2, 3, 0, 1],
        [3, 2, 1, 0],
    ] {
        let run = storage
            .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
            .await
            .expect("run");
        let admission = Arc::new(Mutex::new(HostCommandAdmission::default()));
        let order = Arc::new(ReplayOrder::new(&[], &admission));
        let parking = RunParking::new(admission, CancellationToken::new(), Arc::clone(&order));
        let mut entries = Vec::new();
        for seq in TIMER..=IN_HAND {
            let entry = storage
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id: run.id,
                    seq,
                    kind: "agent_call".into(),
                    args_hash: String::new(),
                    request: serde_json::Value::Null,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
                .expect("intent");
            entries.push(entry.id);
        }
        let finish = async |seq: u64| {
            storage
                .complete_workflow_journal_entry(entries[seq as usize], serde_json::Value::Null)
                .await
                .expect("completion");
        };
        let answering =
            |seq| Answering::new(storage.clone(), run.id, Arc::clone(&order), seq, None);
        // Two run beside the loop, which has the last in its hand. All three
        // have finished before the script hears of any.
        let mut beside = std::collections::HashMap::from([(1, answering(1)), (2, answering(2))]);
        order.reached(IN_HAND);
        for seq in 1..=IN_HAND {
            finish(seq).await;
        }

        for (given, seq) in heard.into_iter().enumerate() {
            let (reply, answer) = oneshot::channel();
            if seq == TIMER {
                // Entered once the script says it heard it go off.
                fire(&order, seq).await;
                let _ = reply.send(());
                finish(seq).await;
                order
                    .put_before_the_unheard(storage.as_ref(), run.id, seq)
                    .await;
                order.heard(seq, None).await;
            } else if seq == IN_HAND {
                let mut passing = JoinSet::new();
                answering(seq)
                    .answer(reply, (), &parking, &mut passing)
                    .await;
                while passing.join_next().await.is_some() {}
            } else {
                let answering = beside.remove(&seq).expect("given once");
                answering.give(parking.begin_work(), reply, ()).await;
            }
            answer.await.expect("an answer");

            let mut journal = storage
                .list_workflow_journal(run.id)
                .await
                .expect("journal");
            journal.retain(|entry| entry.completed_order.is_some());
            journal.sort_by_key(|entry| entry.completed_order);
            let first: Vec<_> = journal[..=given].iter().map(|entry| entry.seq).collect();
            assert_eq!(first, heard[..=given], "of {heard:?}");
        }
    }
}
