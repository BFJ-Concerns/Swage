use std::time::Duration;

use super::ReplayOrder;

/// A run never stands still for an answer its script no longer asks for,
/// however that came about: the answers it does ask for reach it.
#[tokio::test(start_paused = true)]
async fn an_answer_does_not_wait_for_ever_for_one_never_asked_for() {
    let order = ReplayOrder::first_heard([1, 0].into());

    tokio::time::timeout(Duration::from_secs(300), order.turn_of(0))
        .await
        .expect("the answer goes to the script");
}

/// While the script goes on asking, an answer keeps its place, however long
/// the whole of it takes.
#[tokio::test(start_paused = true)]
async fn an_answer_waits_while_the_script_goes_on_asking() {
    let order = ReplayOrder::first_heard((1..=10).chain([0]).collect());
    let last = order.turn_of(0);
    tokio::pin!(last);

    for seq in 1..=10 {
        tokio::select! {
            biased;
            () = &mut last => panic!("heard before {seq}"),
            () = tokio::time::sleep(Duration::from_secs(20)) => {}
        }
        order.turn_of(seq).await;
        order.heard(seq);
    }
    last.await;
}
