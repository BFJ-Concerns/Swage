//! A schedule's answers follow the work its run started, even when people
//! and other agents are using the same conversation.

use swage_protocol::client::question::{
    AnswerScope, QuestionPlace, QuestionSubject, RememberedAnswer, RememberedFor,
};
use swage_storage::{NewScheduleRun, ScheduleRunState, ScheduleRunTrigger, ScheduleRunUpdate};
use swage_tool::question::ToolQuestion;

use super::{Installation, SessionOrigin, SessionPolicy, Uuid};
use crate::question::{SessionAnswers, waiting};

fn subject() -> QuestionSubject {
    QuestionSubject::Site {
        host: "photos.example".into(),
    }
}

impl Installation {
    async fn schedule_turn(&self, schedule_id: Uuid, session_id: Uuid) -> (Uuid, Uuid) {
        let store = &self.state.storage;
        store
            .remember_answer(
                RememberedAnswer {
                    subject: subject(),
                    remembered_for: RememberedFor::Schedule { schedule_id },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        let run = store
            .create_schedule_run(NewScheduleRun::pending(
                schedule_id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        let turn = self.turn_begins(session_id).await;
        store
            .update_schedule_run(
                run.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Running),
                    session_id: Some(session_id),
                    turn_id: Some(turn),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        (turn, run.id)
    }

    async fn asks_for_schedule(&self, session: Uuid, turn: Uuid) -> bool {
        let question = ToolQuestion {
            subject: QuestionSubject::Site {
                host: format!("{turn}.example"),
            },
            prompt: "Open this site?".into(),
            tool_name: "browser_navigate".into(),
            arguments: serde_json::json!({}),
            context: None,
            timeout_secs: None,
            timeout_policy: None,
            hook_name: None,
            under_way: None,
            gone: None,
        };
        waiting::leave(&self.state, session, "gateway", Some(turn), question)
            .await
            .unwrap();
        let asked = self
            .state
            .storage
            .list_all_pending()
            .await
            .unwrap()
            .into_iter()
            .find(|asked| waiting::asked_in(asked) == Some(turn))
            .unwrap();
        let place: QuestionPlace = asked.place.unwrap();
        let allowed = SessionAnswers::load_at(&self.state, &place)
            .await
            .cover(&subject());
        assert_eq!(asked.offered.contains(&AnswerScope::Schedule), allowed);
        allowed
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_turn_in_a_finished_runs_session_has_no_schedule_answers() {
    let on = Installation::new().await;
    let schedule_id = on
        .schedule(
            SessionPolicy::Fresh {
                topic_id: Some(on.topic),
                agent_id: "gateway".into(),
            },
            None,
        )
        .await;
    let session = on.open(SessionOrigin::ScheduleRun { schedule_id }).await;
    let (turn, run) = on.schedule_turn(schedule_id, session).await;
    assert!(on.asks_for_schedule(session, turn).await);
    on.turn_ends(turn).await;
    on.state
        .storage
        .update_schedule_run(
            run,
            ScheduleRunUpdate {
                state: Some(ScheduleRunState::Completed),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let later = on.turn_begins(session).await;
    assert!(!on.asks_for_schedule(session, later).await);
    assert!(
        !SessionAnswers::load(&on.state, session)
            .await
            .cover(&subject())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continuing_schedule_gives_no_answers_to_existing_helpers_or_workers() {
    let on = Installation::new().await;
    let session_id = on.conversation().await;
    let helper = on
        .open(SessionOrigin::Delegation {
            parent_session_id: session_id,
        })
        .await;
    let workflow = on.run_from(Some(session_id)).await;
    let worker = on
        .open(SessionOrigin::WorkflowWorker {
            run_id: workflow.id,
        })
        .await;
    let helping = on.turn_begins(helper).await;
    let working = on.turn_begins(worker).await;
    let schedule = on
        .schedule(SessionPolicy::Continuation { session_id }, None)
        .await;
    let (turn, _) = on.schedule_turn(schedule, session_id).await;
    assert!(on.asks_for_schedule(session_id, turn).await);
    assert!(!on.asks_for_schedule(helper, helping).await);
    assert!(!on.asks_for_schedule(worker, working).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continuing_schedule_gives_no_answers_to_independent_session_actions() {
    let on = Installation::new().await;
    let session_id = on.conversation().await;
    let schedule = on
        .schedule(SessionPolicy::Continuation { session_id }, None)
        .await;
    let (turn, _) = on.schedule_turn(schedule, session_id).await;
    assert!(on.asks_for_schedule(session_id, turn).await);
    assert!(
        !SessionAnswers::load(&on.state, session_id)
            .await
            .cover(&subject())
    );

    // Its own request can outlive it. A button already in use in the same
    // conversation, handing work on at the same time, has no such answer.
    use crate::work_behind::{Asker, TURN, keep, of_request};
    let requested = of_request(&on.state, session_id, Some(Asker::Turn(turn)))
        .await
        .unwrap();
    let separate = of_request(
        &on.state,
        session_id,
        Some(Asker::ReplyControl(Uuid::new_v4())),
    )
    .await
    .unwrap();
    on.turn_ends(turn).await;
    for (work, allowed) in [(&requested, true), (&separate, false)] {
        let child = on
            .open(SessionOrigin::Delegation {
                parent_session_id: session_id,
            })
            .await;
        let child_turn = on.turn_begins(child).await;
        keep(&on.state, Some(child), TURN, child_turn, work)
            .await
            .unwrap();
        assert_eq!(on.asks_for_schedule(child, child_turn).await, allowed);
    }
}
