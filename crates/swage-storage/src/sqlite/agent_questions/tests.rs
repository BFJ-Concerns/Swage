use super::*;
use crate::agent_questions::{Edit, EditFault};
use crate::{
    ApprovalStore, NewThread, NewToolCall, NewTurn, SessionStore, ThreadStore, ToolCallStore,
    TopicStore, TurnState, TurnStore,
};
use swage_protocol::client::agent_question::{
    PersonAnswer, QuestionProgress, QuestionWording, RespondToQuestion, SuggestedAnswer,
};

async fn run(db: &SqliteStorage) -> Uuid {
    let topic = db.general_scope().await.unwrap();
    let session = db
        .create_session(crate::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        db,
        NewThread {
            session_id: session.id,
            agent_id: "writer".into(),
        },
    )
    .await
    .unwrap();
    turn_in(db, thread.id).await
}

async fn turn_in(db: &SqliteStorage, thread_id: Uuid) -> Uuid {
    db.create_turn(NewTurn {
        thread_id,
        agent_id: "writer".into(),
        state: TurnState::Processing,
        user_input: Some("Plan a trip".into()),
        parent_turn_id: None,
    })
    .await
    .unwrap()
    .id
}

fn wording(label: &str) -> QuestionWording {
    QuestionWording {
        question: "How should we travel?".into(),
        suggestions: vec![SuggestedAnswer {
            label: label.into(),
            explanation: "Direct".into(),
        }],
        multiple: false,
    }
}

async fn ask(db: &SqliteStorage, turn: Uuid, wait: bool) -> Record {
    db.change_agent_questions(Change::Edit {
        route: Default::default(),
        turn,
        hold: true,
        edits: vec![Edit::Ask {
            wording: wording("Train"),
            wait,
        }],
        minutes: Some(15),
    })
    .await
    .unwrap()
    .unwrap()
    .remove(0)
}

fn response(id: Uuid, response: RespondToQuestion) -> Change {
    Change::Respond {
        id,
        response,
        source: None,
    }
}

fn send(id: Uuid) -> Change {
    response(
        id,
        RespondToQuestion::Send {
            revision: 1,
            answer: PersonAnswer::Choices { indices: vec![0] },
        },
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_keeps_the_question_and_an_answer_names_the_version_seen_once_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ask.db");
    let db = SqliteStorage::open(&path).unwrap();
    let turn = run(&db).await;
    let q = ask(&db, turn, false).await;
    let id = q.view.id;
    assert_eq!(q.view.deadline, None);
    db.change_agent_questions(response(id, RespondToQuestion::Begin { revision: 1 }))
        .await
        .unwrap()
        .unwrap();
    let review = db
        .change_agent_questions(Change::Review { turn })
        .await
        .unwrap()
        .unwrap();
    assert!(review[0].view.drafting);
    assert!(
        db.change_agent_questions(Change::Review { turn })
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    let changed = db
        .change_agent_questions(Change::Edit {
            route: Default::default(),
            turn,
            hold: true,
            edits: vec![Edit::Revise {
                number: q.number,
                question: None,
                suggestions: Some(wording("Bus").suggestions),
                multiple: None,
                wait: Some(true),
            }],
            minutes: Some(2),
        })
        .await
        .unwrap()
        .unwrap();
    assert!(changed[0].view.waiting);
    assert_eq!(changed[0].view.deadline, None);
    db.update_turn_state(turn, TurnState::Interrupted)
        .await
        .unwrap();
    drop(db);
    let db = SqliteStorage::open(&path).unwrap();
    let open = db.agent_questions(Scope::Open).await.unwrap();
    assert_eq!(open, changed);
    let other = SqliteStorage::open(&path).unwrap();
    let (a, b) = tokio::join!(
        db.change_agent_questions(send(id)),
        other.change_agent_questions(send(id))
    );
    let results = [a.unwrap(), b.unwrap()];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(results.contains(&Err(Refused::Closed)));
    assert!(db.agent_questions(Scope::Open).await.unwrap().is_empty());
    let pending = db.agent_questions(Scope::PendingDelivery).await.unwrap();
    assert_eq!(pending.len(), 1);
    let row = &pending[0];
    assert_eq!(row.arrivals.len(), 1);
    assert_eq!(row.view.wording, wording("Bus"));
    let QuestionProgress::Answered {
        wording: answered,
        revision: 1,
        ..
    } = &row.view.progress
    else {
        panic!()
    };
    assert_eq!(*answered, wording("Train"));
    db.change_agent_questions(Change::Queued {
        id,
        notice: row.arrivals[0].id,
    })
    .await
    .unwrap()
    .unwrap();
    assert!(
        db.agent_questions(Scope::PendingDelivery)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(db.list_approvals().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_keeps_waits_and_drafts_until_discard_but_stop_takes_everything_back() {
    let db = SqliteStorage::in_memory().unwrap();
    for state in [
        TurnState::Completed,
        TurnState::Cancelled,
        TurnState::Failed,
        TurnState::Incomplete,
        TurnState::Refused,
    ] {
        let turn = run(&db).await;
        let q = ask(&db, turn, true).await;
        let optional = ask(&db, turn, false).await;
        let draft = ask(&db, turn, false).await.view.id;
        db.change_agent_questions(response(draft, RespondToQuestion::Begin { revision: 1 }))
            .await
            .unwrap()
            .unwrap();
        db.update_turn_state(turn, state.clone()).await.unwrap();
        let history = db
            .agent_questions(Scope::Thread(q.view.thread_id))
            .await
            .unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[1].view.id, optional.view.id);
        assert_eq!(history[1].view.progress, QuestionProgress::Unanswered);
        if state == TurnState::Completed {
            assert!(history[0].view.waiting && history[2].view.drafting);
            db.change_agent_questions(response(draft, RespondToQuestion::Discard { revision: 1 }))
                .await
                .unwrap()
                .unwrap();
            db.change_agent_questions(send(q.view.id))
                .await
                .unwrap()
                .unwrap();
        } else {
            assert_eq!(
                db.change_agent_questions(send(q.view.id)).await.unwrap(),
                Err(Refused::Closed)
            );
        }
        assert!(db.agent_questions(Scope::Open).await.unwrap().is_empty());
    }
}

/// Only Swage stopping leaves interrupted work to go on. A Stop that comes as
/// the turn completes, and a wait for permission that ran out, end it, so an
/// answer could start nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_outlives_an_interruption_only_where_the_work_does() {
    use crate::model::{TURN_RECOVERY_REASON, TURN_SHUTDOWN_REASON, TurnEnding};

    let interrupted = |reason: &str| TurnEnding::Interrupted(reason.into());
    for (ending, stopped, lives) in [
        (
            TurnEnding::ShutDown(TURN_SHUTDOWN_REASON.into()),
            false,
            true,
        ),
        (interrupted(TURN_RECOVERY_REASON), false, true),
        (interrupted("Nobody answered in time"), false, false),
        (TurnEnding::Completed, false, true),
        (TurnEnding::Completed, true, false),
    ] {
        let db = SqliteStorage::in_memory().unwrap();
        let turn = run(&db).await;
        let waiting = ask(&db, turn, true).await.view;
        let draft = ask(&db, turn, false).await.view.id;
        db.change_agent_questions(response(draft, RespondToQuestion::Begin { revision: 1 }))
            .await
            .unwrap()
            .unwrap();
        if stopped {
            let stop = crate::NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(waiting.session_id),
                entity_kind: "turn".into(),
                entity_id: turn.to_string(),
                event_kind: TURN_STOP_REQUESTED.into(),
                summary: "Stopped".into(),
                metadata: Default::default(),
            };
            crate::AuditStore::create_audit_event(&db, stop)
                .await
                .unwrap();
        }
        let case = format!("{ending:?}, stopped: {stopped}");
        db.end_turn(waiting.thread_id, turn, None, Vec::new(), ending)
            .await
            .unwrap();
        for id in [waiting.id, draft] {
            let taken = db.change_agent_questions(send(id)).await.unwrap();
            assert_eq!(taken.is_ok(), lives, "{case}");
        }
        let owed = db.agent_questions(Scope::PendingDelivery).await.unwrap();
        assert_eq!(owed.len(), if lives { 2 } else { 0 }, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn expiry_releases_the_wait_once_and_only_a_living_turn_takes_the_late_answer() {
    let db = SqliteStorage::in_memory().unwrap();
    let turn = run(&db).await;
    let q = ask(&db, turn, true).await;
    assert_eq!(
        q.view.deadline.unwrap() - q.view.asked_at,
        chrono::Duration::minutes(15)
    );
    db.with_conn(|c| c.execute("UPDATE agent_questions SET record=json_set(record, '$.view.deadline', '2020-01-01T00:00:00Z')", [])).await.unwrap();
    assert!(
        db.change_agent_questions(Change::Review { turn })
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    let row = db.agent_questions(Scope::Open).await.unwrap().remove(0);
    assert!(row.view.timed_out && !row.view.waiting);
    assert_eq!(row.arrivals.len(), 1);
    assert!(row.arrivals[0].answer.is_none());
    let sent = db
        .change_agent_questions(send(q.view.id))
        .await
        .unwrap()
        .unwrap();
    // The answer takes the place of the word that none came.
    assert_eq!(sent[0].arrivals.len(), 1);
    assert!(sent[0].arrivals[0].answer.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_edits_and_replies_cannot_change_other_questions_or_other_turns() {
    let db = SqliteStorage::in_memory().unwrap();
    let turn = run(&db).await;
    let other = run(&db).await;
    let q = ask(&db, turn, true).await;
    let id = q.view.id;
    let refused = |at, fault| Err(Refused::Edit { at, fault });
    let from_elsewhere = Change::Edit {
        route: Default::default(),
        turn: other,
        hold: true,
        edits: vec![Edit::Withdraw { number: q.number }],
        minutes: None,
    };
    assert_eq!(
        db.change_agent_questions(from_elsewhere).await.unwrap(),
        refused(0, EditFault::Unknown)
    );
    let bad = Change::Edit {
        route: Default::default(),
        turn,
        hold: true,
        edits: vec![
            Edit::Withdraw { number: q.number },
            Edit::Ask {
                wording: wording(" "),
                wait: false,
            },
        ],
        minutes: None,
    };
    assert_eq!(
        db.change_agent_questions(bad).await.unwrap(),
        refused(1, EditFault::Incomplete(0))
    );
    let twice = Change::Edit {
        route: Default::default(),
        turn,
        hold: true,
        edits: vec![
            Edit::Withdraw { number: q.number },
            Edit::Withdraw { number: q.number },
        ],
        minutes: None,
    };
    assert_eq!(
        db.change_agent_questions(twice).await.unwrap(),
        refused(1, EditFault::NamedTwice)
    );
    for indices in [vec![], vec![1], vec![0, 0]] {
        let invalid = response(
            id,
            RespondToQuestion::Send {
                revision: 1,
                answer: PersonAnswer::Choices { indices },
            },
        );
        assert_eq!(
            db.change_agent_questions(invalid).await.unwrap(),
            Err(Refused::Invalid)
        );
    }
    assert_eq!(db.agent_questions(Scope::Open).await.unwrap(), [q]);
    let released = db
        .change_agent_questions(Change::Abandon {
            turn,
            questions: vec![id],
        })
        .await
        .unwrap()
        .unwrap();
    assert!(released[0].open() && !released[0].view.waiting);
    db.with_conn(|conn| conn.execute("DELETE FROM sessions", []))
        .await
        .unwrap();
    assert!(db.agent_questions(Scope::Open).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn registered_values_in_the_question_and_the_answer_are_private() {
    use crate::store::SecretStore;
    let db = SqliteStorage::in_memory().unwrap();
    let turn = run(&db).await;
    db.registered_secret_values()
        .replace(vec!["sensitive words".into()]);
    let q = db
        .change_agent_questions(Change::Edit {
            route: Default::default(),
            turn,
            hold: true,
            edits: vec![Edit::Ask {
                wording: wording("sensitive words"),
                wait: false,
            }],
            minutes: None,
        })
        .await
        .unwrap()
        .unwrap()
        .remove(0);
    assert!(
        !q.view.wording.suggestions[0]
            .label
            .contains("sensitive words")
    );
    db.change_agent_questions(response(
        q.view.id,
        RespondToQuestion::Send {
            revision: 1,
            answer: PersonAnswer::Text {
                text: "without sensitive words".into(),
            },
        },
    ))
    .await
    .unwrap()
    .unwrap();
    let result = db
        .agent_questions(Scope::PendingDelivery)
        .await
        .unwrap()
        .remove(0);
    let QuestionProgress::Answered {
        answer: PersonAnswer::Text { text },
        ..
    } = result.view.progress
    else {
        panic!("expected a written answer");
    };
    assert!(text.contains("without") && !text.contains("sensitive words"));
    db.update_turn_state(turn, TurnState::Cancelled)
        .await
        .unwrap();
    assert!(
        db.agent_questions(Scope::PendingDelivery)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn taking_up_a_draft_suspends_the_clock_and_discard_resumes_only_the_time_left() {
    let db = SqliteStorage::in_memory().unwrap();
    let turn = run(&db).await;
    let q = ask(&db, turn, true).await;
    let id = q.view.id;
    let almost_over = Utc::now() + chrono::Duration::seconds(30);
    db.with_conn(|c| {
        c.execute(
            "UPDATE agent_questions SET record=json_set(record, '$.view.deadline', ?1)",
            [almost_over.to_rfc3339()],
        )
    })
    .await
    .unwrap();
    let paused = db
        .change_agent_questions(response(id, RespondToQuestion::Begin { revision: 1 }))
        .await
        .unwrap()
        .unwrap();
    assert!(paused[0].view.drafting && paused[0].view.deadline.is_none());
    let before = Utc::now();
    let resumed = db
        .change_agent_questions(response(id, RespondToQuestion::Discard { revision: 1 }))
        .await
        .unwrap()
        .unwrap();
    let deadline = resumed[0].view.deadline.unwrap();
    assert!(deadline > before && deadline <= Utc::now() + chrono::Duration::seconds(30));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_turn_can_reword_or_take_back_what_an_earlier_one_left_waiting() {
    let db = SqliteStorage::in_memory().unwrap();
    let earlier = run(&db).await;
    let kept = ask(&db, earlier, true).await;
    let dropped = ask(&db, earlier, true).await;
    assert_ne!(kept.number, dropped.number);
    db.update_turn_state(earlier, TurnState::Completed)
        .await
        .unwrap();
    let later = turn_in(&db, kept.view.thread_id).await;
    let edit = |edits| Change::Edit {
        route: Default::default(),
        turn: later,
        hold: true,
        edits,
        minutes: None,
    };
    db.change_agent_questions(edit(vec![
        Edit::Revise {
            number: kept.number,
            question: Some("Which day suits you?".into()),
            suggestions: None,
            multiple: None,
            wait: None,
        },
        Edit::Withdraw {
            number: dropped.number,
        },
    ]))
    .await
    .unwrap()
    .unwrap();
    let open = db.agent_questions(Scope::Open).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].view.wording.question, "Which day suits you?");
    // What the change left out is as it was.
    assert_eq!(
        open[0].view.wording.suggestions,
        kept.view.wording.suggestions
    );
    assert!(open[0].view.waiting);
    // The turn that took it over is the one it now ends with.
    assert_eq!(db.agent_questions(Scope::Turn(later)).await.unwrap(), open);
    assert_eq!(
        db.change_agent_questions(edit(vec![Edit::Withdraw {
            number: dropped.number
        }]))
        .await
        .unwrap(),
        Err(Refused::Edit {
            at: 0,
            fault: EditFault::Withdrawn
        })
    );
    db.update_turn_state(later, TurnState::Cancelled)
        .await
        .unwrap();
    assert!(db.agent_questions(Scope::Open).await.unwrap().is_empty());
}

/// What an earlier turn left waiting, whether its call stayed for the answer
/// or not, waits as the turn that changes it can: in the call, or with the
/// conversation where nobody attends.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_left_waiting_waits_as_the_turn_that_changes_it_can() {
    for (stayed, can_stay, wait) in [
        (false, true, None),
        (false, true, Some(true)),
        (true, true, None),
        (true, false, None),
        (true, false, Some(true)),
        (false, false, None),
    ] {
        let db = SqliteStorage::in_memory().unwrap();
        let earlier = run(&db).await;
        let kept = ask(&db, earlier, true).await;
        let edit = |turn, hold, number, wait| Change::Edit {
            route: Default::default(),
            turn,
            hold,
            edits: vec![Edit::Revise {
                number,
                question: None,
                suggestions: None,
                multiple: None,
                wait,
            }],
            minutes: Some(5),
        };
        db.change_agent_questions(edit(earlier, stayed, kept.number, Some(true)))
            .await
            .unwrap()
            .unwrap();
        db.update_turn_state(earlier, TurnState::Interrupted)
            .await
            .unwrap();
        let later = turn_in(&db, kept.view.thread_id).await;
        let left = db
            .change_agent_questions(edit(later, can_stay, kept.number, wait))
            .await
            .unwrap()
            .unwrap();
        assert!(left[0].view.waiting);
        assert_eq!(
            left[0].holds_call(),
            can_stay,
            "{stayed} {can_stay} {wait:?}"
        );
        // Its time runs on as it was.
        assert_eq!(left[0].view.deadline, kept.view.deadline);
    }
}

/// An answer handed to a waiting call as Swage stops: the agent has it only
/// where the call's result was recorded, and it is owed again otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_a_call_took_is_owed_again_only_where_its_result_was_never_recorded() {
    for reached_the_agent in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ask.db");
        let db = SqliteStorage::open(&path).unwrap();
        let turn = run(&db).await;
        let id = ask(&db, turn, true).await.view.id;
        let call = db
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: turn,
                agent_id: "writer".into(),
                call_id: "call-1".into(),
                tool: "ask_person".into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                display_summary: None,
                position: 0,
                parent_call_id: None,
            })
            .await
            .unwrap()
            .id;
        let answered = db.change_agent_questions(send(id)).await.unwrap().unwrap();
        db.change_agent_questions(Change::Taken {
            id,
            notice: answered[0].arrivals[0].id,
            call,
        })
        .await
        .unwrap()
        .unwrap();
        if reached_the_agent {
            db.update_tool_call_result(
                call, "Train", "Train", "success", 1, false, None, None, None,
            )
            .await
            .unwrap();
        }
        db.update_turn_state(turn, TurnState::Interrupted)
            .await
            .unwrap();
        drop(db);

        let db = SqliteStorage::open(&path).unwrap();
        for _ in 0..2 {
            let owed = db.agent_questions(Scope::PendingDelivery).await.unwrap();
            let owed: Vec<_> = owed.iter().flat_map(|row| &row.arrivals).collect();
            if reached_the_agent {
                assert!(owed.is_empty());
            } else {
                assert_eq!(owed.len(), 1);
                assert!(owed[0].taken_by.is_none() && owed[0].answer.is_some());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_answer_and_its_inbox_entry_commit_together_across_restart() {
    use crate::{
        ChannelQueueStore, NewChannelInboundMessage, PendingChannelOrigin, model::ChatAnswerSource,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ask.db");
    let db = SqliteStorage::open(&path).unwrap();
    let turn = run(&db).await;
    let q = ask(&db, turn, false).await;
    let message = NewChannelInboundMessage {
        integration: "telegram".into(),
        account: "bot".into(),
        conversation: "777".into(),
        sender: "777".into(),
        external_id: "23".into(),
        content: "1".into(),
        ..Default::default()
    };
    db.ingest_channel_inbound(vec![message.clone()], "telegram", "bot", "23")
        .await
        .unwrap();
    let inbox = db.list_pending_channel_messages().await.unwrap().remove(0);
    let answer = |chat: &str| Change::Respond {
        id: q.view.id,
        response: RespondToQuestion::Send {
            revision: 1,
            answer: PersonAnswer::Choices { indices: vec![0] },
        },
        source: Some(ChatAnswerSource {
            inbox_id: Some(inbox.id),
            chat: PendingChannelOrigin {
                integration: "telegram".into(),
                account: "bot".into(),
                conversation: chat.into(),
            },
        }),
    };
    assert!(db.change_agent_questions(answer("888")).await.is_err());
    assert_eq!(db.list_pending_channel_messages().await.unwrap().len(), 1);
    assert!(db.agent_questions(Scope::One(q.view.id)).await.unwrap()[0].open());
    db.change_agent_questions(answer("777"))
        .await
        .unwrap()
        .unwrap();
    drop(db);
    let db = SqliteStorage::open(&path).unwrap();
    assert_eq!(
        db.ingest_channel_inbound(vec![message], "telegram", "bot", "23")
            .await
            .unwrap(),
        0
    );
    assert!(db.list_pending_channel_messages().await.unwrap().is_empty());
    let due = db.agent_questions(Scope::PendingDelivery).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].arrivals.len(), 1);
    assert_eq!(
        due[0].arrivals[0].answer,
        Some(PersonAnswer::Choices { indices: vec![0] })
    );
}

/// The chat goes on showing the question, so what it showed and when outlives
/// the conversation. What was asked and answered does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_question_leaves_only_when_a_chat_was_shown_it() {
    use crate::{PendingChannelOrigin, agent_questions::ChatCopy, model::ChatAnswerSource};
    let chat = |conversation: &str| PendingChannelOrigin {
        integration: "telegram".into(),
        account: "bot".into(),
        conversation: conversation.into(),
    };
    let db = SqliteStorage::in_memory().unwrap();
    let turn = run(&db).await;
    let q = ask(&db, turn, true).await;
    for conversation in ["777", "888"] {
        let copy = ChatCopy {
            chat: chat(conversation),
            revision: 1,
            started_at: Utc::now(),
            delivered_at: None,
            message_ids: vec![2],
            pending: None,
        };
        let id = q.view.id;
        let kept = db.change_agent_questions(Change::Chat { id, copy }).await;
        assert!(kept.unwrap().is_ok());
    }
    let answer = Change::Respond {
        id: q.view.id,
        response: RespondToQuestion::Send {
            revision: 1,
            answer: PersonAnswer::Text {
                text: "Somewhere private".into(),
            },
        },
        source: Some(ChatAnswerSource {
            inbox_id: None,
            chat: chat("888"),
        }),
    };
    let answered = db.change_agent_questions(answer).await.unwrap().unwrap();
    assert!(
        db.removed_question_copies(&chat("777"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(db.delete_session(q.view.session_id).await.unwrap());
    let kept = db.removed_question_copies(&chat("777")).await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].copy.message_ids, [2]);
    assert_eq!(Some(kept[0].closed_at), answered[0].closed_at);
    // The chat that answered knows that it is closed.
    assert!(
        db.removed_question_copies(&chat("888"))
            .await
            .unwrap()
            .is_empty()
    );
    let text: String = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT group_concat(chat || copy || closed_at) FROM removed_question_copies",
                [],
                |row| row.get(0),
            )
        })
        .await
        .unwrap();
    assert!(!text.contains(&q.view.wording.question));
    assert!(!text.contains("Somewhere private"));
}
