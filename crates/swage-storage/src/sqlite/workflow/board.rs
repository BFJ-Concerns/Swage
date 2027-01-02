//! Keep board writes under one run's transaction. For a send, look up
//! (run, author, request_id) before reading today's followers. Compare
//! the intent on a retry, then return the existing post. Only a fresh
//! send checks liveness, resolves targets and writes the post, deliveries
//! and work due together. Never wait for a worker inside the transaction.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha512};
use swage_protocol::client::workflow::{
    WorkflowRunEventSource,
    board::{
        AddressedTurns, BoardDelivery, BoardDeliveryReason, BoardDeliveryState, BoardDestination,
        BoardDirectory, BoardFollowRequest, BoardFollower, BoardMember, BoardPost,
        BoardPostRequest, BoardReceipt, BoardRole, BoardTarget, WorkflowBoard,
    },
};
use uuid::Uuid;

use super::{
    BOARD_SPECIALIST_REQUESTED_EVENT, JOURNAL_COLUMNS, NEVER_GOES_ON, complete_entry,
    insert_run_event, journal_row, time, uuid,
};
use crate::{
    BoardPublication, BoardRefusal, BoardResult, BoardWorkerSettings, NewBoardPost,
    NewWorkflowRunEvent, SpecialistOutcome, WorkflowJournalRecord,
};

pub(super) const BOARD_WORKER_DUE_EVENT: &str = "board.worker_due";

fn settle(
    tx: &rusqlite::Transaction<'_>,
    run: &str,
    entry: Uuid,
    result: serde_json::Value,
) -> rusqlite::Result<WorkflowJournalRecord> {
    // Do not publish if this intent was already settled by a run ending.
    tx.query_row(
        "SELECT 1 FROM workflow_journal
         WHERE id=?1 AND run_id=?2 AND kind='board' AND status='started'",
        params![entry.to_string(), run],
        |_| Ok(()),
    )?;
    complete_entry(tx, entry, result)
}

pub(super) fn open(
    conn: &Connection,
    opening_id: Uuid,
    board: BoardDirectory,
) -> rusqlite::Result<Option<WorkflowJournalRecord>> {
    let tx = conn.unchecked_transaction()?;
    let run = board.run_id.to_string();
    let opening = opening_id.to_string();
    let policy = match board.addressed_turns {
        AddressedTurns::NextTurn => "next_turn",
        AddressedTurns::WhenIdle => "when_idle",
    };
    let inserted = tx.execute(
        "INSERT INTO workflow_boards (run_id, opening_id, addressed_turns)
         SELECT id, ?2, ?3 FROM workflow_runs WHERE id = ?1 AND state = 'running'
         ON CONFLICT(run_id) DO NOTHING",
        params![run, opening, policy],
    )?;
    if inserted == 0 {
        return tx
            .query_row(
                &format!(
                    "SELECT {JOURNAL_COLUMNS} FROM workflow_journal
                WHERE run_id=?1 AND id=?2 AND status='completed' AND EXISTS
                (SELECT 1 FROM workflow_boards WHERE run_id=?1 AND opening_id=?2)"
                ),
                params![run, opening],
                journal_row,
            )
            .optional();
    }
    for member in board.members {
        let (role, worker) = match member.role {
            BoardRole::Operator => ("operator", None),
            BoardRole::Workflow => ("workflow", None),
            BoardRole::Worker { worker_id } => ("worker", Some(worker_id.to_string())),
            BoardRole::Specialist => ("specialist", None),
        };
        tx.execute(
            "INSERT INTO workflow_board_members
             (run_id, id, address, responsibility, role, worker_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                run,
                member.id.to_string(),
                member.address,
                member.responsibility,
                role,
                worker
            ],
        )?;
    }
    let entry = settle(&tx, &run, opening_id, serde_json::json!({"run_id":run}))?;
    tx.commit()?;
    Ok(Some(entry))
}

pub(super) fn directory(
    conn: &Connection,
    run_id: Uuid,
) -> rusqlite::Result<Option<BoardDirectory>> {
    let run = run_id.to_string();
    let Some(addressed_turns) = conn
        .query_row(
            "SELECT addressed_turns FROM workflow_boards WHERE run_id = ?1",
            [&run],
            |row| match row.get::<_, String>(0)?.as_str() {
                "next_turn" => Ok(AddressedTurns::NextTurn),
                "when_idle" => Ok(AddressedTurns::WhenIdle),
                _ => Err(rusqlite::Error::InvalidQuery),
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut query = conn.prepare(&format!(
        "SELECT m.id, m.address, m.responsibility, m.role, m.worker_id,
                ({WORKER_CLOSED_BY} IS NULL) AS available
         FROM workflow_board_members m
         WHERE m.run_id = ?1 ORDER BY m.address"
    ))?;
    let members = query
        .query_map([run], |row| {
            Ok(BoardMember {
                id: uuid(row.get(0)?)?,
                address: row.get(1)?,
                responsibility: row.get(2)?,
                role: match row.get::<_, String>(3)?.as_str() {
                    "operator" => BoardRole::Operator,
                    "workflow" => BoardRole::Workflow,
                    "worker" => BoardRole::Worker {
                        worker_id: uuid(row.get(4)?)?,
                    },
                    "specialist" => BoardRole::Specialist,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                },
                available: row.get(5)?,
                // The gateway's to say, from the settings of the moment.
                cannot_post: false,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(BoardDirectory {
        run_id,
        addressed_turns,
        members,
    }))
}

fn ended(conn: &Connection, run: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!("SELECT {NEVER_GOES_ON} FROM workflow_runs r WHERE id=?1"),
        [run],
        |row| row.get(0),
    )
}

const POST_COLUMNS: &str = "p.run_id,p.id,p.seq,p.author_id,p.source_json,p.request_id,p.discussion_id,p.reply_to_id,p.title,p.body,p.posted_at,length(p.findings)";

fn read_post(row: &rusqlite::Row<'_>) -> rusqlite::Result<BoardPost> {
    let discussion: Option<String> = row.get(6)?;
    let title: Option<String> = row.get(8)?;
    let destination = match (title, discussion) {
        (Some(title), _) => BoardDestination::Open { title },
        (None, Some(discussion_id)) => BoardDestination::Discussion {
            discussion_id: uuid(discussion_id)?,
        },
        (None, None) => BoardDestination::Direct,
    };
    Ok(BoardPost {
        run_id: uuid(row.get(0)?)?,
        id: uuid(row.get(1)?)?,
        seq: row.get::<_, i64>(2)? as u64,
        author_id: uuid(row.get(3)?)?,
        source: serde_json::from_str(&row.get::<_, String>(4)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                4,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        posted_at: time(row.get(10)?)?,
        findings_chars: row.get::<_, Option<i64>>(11)?.map(|chars| chars as u64),
        post: BoardPostRequest {
            request_id: uuid(row.get(5)?)?,
            destination,
            body: row.get(9)?,
            addressed: vec![],
            reply_to: row.get::<_, Option<String>>(7)?.map(uuid).transpose()?,
            answers: None,
        },
    })
}

// A closed worker can never take another turn, even if the script later
// opens a worker with the same agent or name.
const WORKER_CLOSED_BY: &str =
    "(SELECT COALESCE(json_extract(j.request_json,'$.closed_by'),'script')
    FROM workflow_journal j
    WHERE j.run_id=m.run_id AND j.kind='worker' AND j.status='completed'
      AND json_extract(j.request_json,'$.action')='close'
      AND json_extract(j.request_json,'$.worker_id')=m.worker_id)";

fn available(conn: &Connection, run: &str, member: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM workflow_board_members m
        WHERE m.run_id=?1 AND m.id=?2 AND {WORKER_CLOSED_BY} IS NULL)"
        ),
        params![run, member],
        |r| r.get(0),
    )
}

fn followers(
    conn: &Connection,
    run: &str,
    discussion: Option<&str>,
) -> rusqlite::Result<Vec<BoardFollower>> {
    conn.prepare(
        "SELECT s.discussion_id,s.member_id FROM workflow_board_subscriptions s
        WHERE s.run_id=?1 AND (?2 IS NULL OR s.discussion_id=?2) AND s.following
        AND NOT EXISTS(SELECT 1 FROM workflow_board_subscriptions later WHERE
            later.run_id=s.run_id AND later.discussion_id=s.discussion_id
            AND later.member_id=s.member_id AND later.seq>s.seq)
        ORDER BY s.seq",
    )?
    .query_map(params![run, discussion], |r| {
        Ok(BoardFollower {
            discussion_id: uuid(r.get(0)?)?,
            member_id: uuid(r.get(1)?)?,
        })
    })?
    .collect()
}

fn parse_reason(reason: &str) -> rusqlite::Result<BoardDeliveryReason> {
    match reason {
        "following" => Ok(BoardDeliveryReason::Following),
        "mention" => Ok(BoardDeliveryReason::Mention),
        "direct" => Ok(BoardDeliveryReason::Direct),
        "question" => Ok(BoardDeliveryReason::Question),
        "specialist" => Ok(BoardDeliveryReason::Specialist),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn delivery_from_row(
    run_id: Uuid,
    ended: bool,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(BoardDelivery, Option<String>)> {
    let reason = parse_reason(&row.get::<_, String>(2)?)?;
    let task: Option<String> = row.get(3)?;
    let closed_by: Option<String> = row.get(10)?;
    let turn_state: Option<String> = row.get(11)?;
    let state: String = row.get(4)?;
    let answer_post_id = row.get::<_, Option<String>>(9)?.map(uuid).transpose()?;
    let delivery = match state.as_str() {
        // No turn carries a request to a specialist: the script takes it up.
        "waiting" if reason == BoardDeliveryReason::Specialist => {
            let started: Option<String> = row.get("started_at")?;
            match started {
                Some(_) if ended && answer_post_id.is_none() => BoardDeliveryState::Missed {
                    reason: "The run ended before this work was finished.".into(),
                },
                None if ended && answer_post_id.is_none() => BoardDeliveryState::Missed {
                    reason: "The run ended before this work was started.".into(),
                },
                Some(at) => BoardDeliveryState::Working { since: time(at)? },
                None => BoardDeliveryState::Waiting,
            }
        }
        "inbox" => BoardDeliveryState::Inbox {
            at: time(row.get(5)?)?,
        },
        "sent" => BoardDeliveryState::Sent {
            turn_id: uuid(row.get(6)?)?,
            notice_only: row.get(7)?,
            turn_failed: matches!(
                turn_state.as_deref(),
                Some("failed" | "cancelled" | "interrupted")
            ),
        },
        "missed" => BoardDeliveryState::Missed {
            reason: row.get(8)?,
        },
        "waiting" if closed_by.as_deref() == Some("script") => BoardDeliveryState::Missed {
            reason: "The worker closed before receiving this post.".into(),
        },
        "waiting" if ended || closed_by.is_some() => BoardDeliveryState::Missed {
            reason: "The run ended before this post reached the worker.".into(),
        },
        "waiting" => BoardDeliveryState::Waiting,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok((
        BoardDelivery {
            run_id,
            post_id: uuid(row.get(0)?)?,
            member_id: uuid(row.get(1)?)?,
            reason,
            delivery,
            answer_post_id,
        },
        task,
    ))
}

fn read_board(
    conn: &Connection,
    run_id: Uuid,
    viewer: Option<Uuid>,
) -> rusqlite::Result<WorkflowBoard> {
    let run = run_id.to_string();
    let directory = directory(conn, run_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let ended = ended(conn, &run)?;
    let viewer_str = viewer.map(|v| v.to_string());
    let mut posts: Vec<BoardPost> = conn
        .prepare(&format!(
            "SELECT {POST_COLUMNS} FROM workflow_board_posts p
             WHERE p.run_id=?1
               AND (?2 IS NULL
                    OR p.discussion_id IS NOT NULL
                    OR p.author_id=?2
                    OR EXISTS(SELECT 1 FROM workflow_board_deliveries d
                              WHERE d.run_id=p.run_id AND d.post_id=p.id AND d.member_id=?2))
             ORDER BY p.seq"
        ))?
        .query_map(params![&run, viewer_str], read_post)?
        .collect::<rusqlite::Result<_>>()?;
    let visible: HashSet<Uuid> = posts.iter().map(|p| p.id).collect();
    // The same permanent closing facts also decide which sends are still
    // possible. Parking or interrupting a resumable run leaves mail waiting.
    let sql = format!(
        "SELECT d.post_id, d.member_id, d.reason, d.task, d.state, d.inbox_at, d.turn_id,
                d.notice_only, d.missed_reason, d.answer_post_id, {WORKER_CLOSED_BY}, t.state,
                d.started_at AS started_at
         FROM workflow_board_deliveries d
         JOIN workflow_board_members m ON m.run_id=d.run_id AND m.id=d.member_id
         JOIN workflow_board_posts p ON p.run_id=d.run_id AND p.id=d.post_id
         LEFT JOIN turns t ON t.id=d.turn_id
         WHERE d.run_id=?1
         ORDER BY p.seq, m.address"
    );
    let mut deliveries = Vec::new();
    let mut addressed_by_post: HashMap<Uuid, Vec<BoardTarget>> = HashMap::new();
    let mut answers_by_post: HashMap<Uuid, Uuid> = HashMap::new();
    for row in conn
        .prepare(&sql)?
        .query_map([&run], |row| delivery_from_row(run_id, ended, row))?
    {
        let (delivery, task) = row?;
        if !visible.contains(&delivery.post_id) {
            continue;
        }
        match delivery.reason {
            BoardDeliveryReason::Following => {}
            BoardDeliveryReason::Mention | BoardDeliveryReason::Direct => {
                addressed_by_post
                    .entry(delivery.post_id)
                    .or_default()
                    .push(BoardTarget::Mention {
                        member_id: delivery.member_id,
                    });
            }
            BoardDeliveryReason::Question => {
                addressed_by_post.entry(delivery.post_id).or_default().push(
                    BoardTarget::Question {
                        member_id: delivery.member_id,
                    },
                );
            }
            BoardDeliveryReason::Specialist => {
                addressed_by_post.entry(delivery.post_id).or_default().push(
                    BoardTarget::Specialist {
                        member_id: delivery.member_id,
                        task: task.unwrap_or_default(),
                    },
                );
            }
        }
        if let Some(answer_id) = delivery.answer_post_id {
            answers_by_post.insert(answer_id, delivery.post_id);
        }
        deliveries.push(delivery);
    }
    for post in &mut posts {
        if let Some(targets) = addressed_by_post.remove(&post.id) {
            post.post.addressed = targets;
        }
        if let Some(question_id) = answers_by_post.get(&post.id) {
            post.post.answers = Some(*question_id);
        }
    }
    Ok(WorkflowBoard {
        directory,
        ended,
        posts,
        followers: followers(conn, &run, None)?,
        deliveries,
    })
}

pub(super) fn snapshot(
    conn: &Connection,
    run_id: Uuid,
    viewer: Option<Uuid>,
) -> rusqlite::Result<WorkflowBoard> {
    let tx = conn.unchecked_transaction()?;
    let board = read_board(&tx, run_id, viewer)?;
    tx.commit()?;
    Ok(board)
}

fn subscribe(
    conn: &Connection,
    run: &str,
    discussion: &str,
    member: &str,
    following: bool,
    source: &str,
) -> rusqlite::Result<()> {
    conn.execute("INSERT INTO workflow_board_subscriptions (run_id,discussion_id,member_id,following,source_json,changed_at)
        VALUES (?1,?2,?3,?4,?5,?6)",params![run,discussion,member,following,source,Utc::now().to_rfc3339()])?;
    Ok(())
}

fn valid_link(
    conn: &Connection,
    run: &str,
    discussion: &str,
    post: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_board_posts
        WHERE run_id=?1 AND discussion_id=?2 AND id=?3)",
        params![run, discussion, post],
        |r| r.get(0),
    )
}

pub(super) fn follow(
    conn: &Connection,
    run_id: Uuid,
    member_id: Uuid,
    choice: BoardFollowRequest,
    source: WorkflowRunEventSource,
) -> rusqlite::Result<BoardResult<WorkflowBoard>> {
    let tx = conn.unchecked_transaction()?;
    let run = run_id.to_string();
    let discussion = choice.discussion_id.to_string();
    let member = member_id.to_string();
    if ended(&tx, &run)? {
        return Ok(Err(BoardRefusal::Closed));
    }
    if !valid_link(&tx, &run, &discussion, &discussion)? || !available(&tx, &run, &member)? {
        return Ok(Err(BoardRefusal::Missing));
    }
    let current = followers(&tx, &run, Some(&discussion))?
        .iter()
        .any(|f| f.member_id == member_id);
    if current != choice.following {
        subscribe(
            &tx,
            &run,
            &discussion,
            &member,
            choice.following,
            &serde_json::json!(source).to_string(),
        )?;
    }
    let board = read_board(&tx, run_id, Some(member_id))?;
    tx.commit()?;
    Ok(Ok(board))
}

fn receipt(
    conn: &Connection,
    mut post: BoardPost,
    already_sent: bool,
) -> rusqlite::Result<BoardReceipt> {
    let run = post.run_id.to_string();
    let post_id = post.id.to_string();
    let run_ended = ended(conn, &run)?;
    let addressed_turns = conn.query_row(
        "SELECT addressed_turns FROM workflow_boards WHERE run_id=?1",
        [&run],
        |row| match row.get::<_, String>(0)?.as_str() {
            "next_turn" => Ok(AddressedTurns::NextTurn),
            "when_idle" => Ok(AddressedTurns::WhenIdle),
            _ => Err(rusqlite::Error::InvalidQuery),
        },
    )?;
    let goes_to = conn
        .prepare(
            "SELECT m.address FROM workflow_board_deliveries d
        JOIN workflow_board_members m ON m.run_id=d.run_id AND m.id=d.member_id
        WHERE d.run_id=?1 AND d.post_id=?2 ORDER BY m.address",
        )?
        .query_map(params![&run, &post_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let sql = format!(
        "SELECT d.post_id, d.member_id, d.reason, d.task, d.state, d.inbox_at, d.turn_id,
                d.notice_only, d.missed_reason, d.answer_post_id, {WORKER_CLOSED_BY}, t.state,
                d.started_at AS started_at
         FROM workflow_board_deliveries d
         JOIN workflow_board_members m ON m.run_id=d.run_id AND m.id=d.member_id
         LEFT JOIN turns t ON t.id=d.turn_id
         WHERE d.run_id=?1 AND d.post_id=?2
         ORDER BY m.address"
    );
    let mut deliveries = Vec::new();
    let mut addressed = Vec::new();
    for row in conn
        .prepare(&sql)?
        .query_map(params![&run, &post_id], |row| {
            delivery_from_row(post.run_id, run_ended, row)
        })?
    {
        let (delivery, task) = row?;
        match delivery.reason {
            BoardDeliveryReason::Following => {}
            BoardDeliveryReason::Mention | BoardDeliveryReason::Direct => {
                addressed.push(BoardTarget::Mention {
                    member_id: delivery.member_id,
                });
            }
            BoardDeliveryReason::Question => {
                addressed.push(BoardTarget::Question {
                    member_id: delivery.member_id,
                });
            }
            BoardDeliveryReason::Specialist => {
                addressed.push(BoardTarget::Specialist {
                    member_id: delivery.member_id,
                    task: task.unwrap_or_default(),
                });
            }
        }
        deliveries.push(delivery);
    }
    post.post.addressed = addressed;
    post.post.answers = conn
        .query_row(
            "SELECT post_id FROM workflow_board_deliveries
             WHERE run_id=?1 AND answer_post_id=?2",
            params![&run, &post_id],
            |r| uuid(r.get(0)?),
        )
        .optional()?;
    let following = match post.post.destination {
        BoardDestination::Open { .. } => followers(conn, &run, Some(&post.id.to_string()))?
            .iter()
            .any(|s| s.member_id == post.author_id),
        BoardDestination::Discussion { discussion_id } => {
            followers(conn, &run, Some(&discussion_id.to_string()))?
                .iter()
                .any(|s| s.member_id == post.author_id)
        }
        BoardDestination::Direct => false,
    };
    Ok(BoardReceipt {
        post,
        already_sent,
        goes_to,
        following,
        addressed_turns,
        deliveries,
    })
}

/// Emit one `board.worker_due` event per idle worker with waiting addressed
/// mail on a `when_idle` board, waking the run if it is parked. Each post
/// raises two at most: the second is for a turn that ended without carrying
/// it. After that it waits for a turn the script gives anyway, or for
/// another post to raise one. An event still untaken for a worker with no
/// such mail left, or closed since, is withdrawn.
fn provision_wakes_for_run(
    tx: &Connection,
    run_id: Uuid,
    only_worker: Option<Uuid>,
) -> rusqlite::Result<bool> {
    let run = run_id.to_string();
    if ended(tx, &run)? {
        return Ok(false);
    }
    let is_when_idle: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM workflow_boards WHERE run_id=?1 AND addressed_turns='when_idle')",
            [&run],
            |r| r.get(0),
        )?;
    if !is_when_idle {
        return Ok(false);
    }
    let only_worker_str = only_worker.map(|w| w.to_string());
    // A turn the script had planned may have carried the mail before the
    // script took this event, or the worker may have closed. Withdraw it, or
    // the script gives an empty turn or sends to nobody. The event stays in
    // the run's record with no wait named as taking it.
    tx.execute(
        &format!(
            "UPDATE workflow_run_events AS e SET delivered_at=?4
         WHERE e.run_id=?1 AND e.kind=?3 AND e.delivered_at IS NULL
           AND (?2 IS NULL OR json_extract(e.payload_json,'$.worker_id')=?2)
           AND NOT EXISTS(SELECT 1 FROM workflow_board_members m
                          JOIN workflow_board_deliveries d
                            ON d.run_id=m.run_id AND d.member_id=m.id
                          WHERE m.run_id=e.run_id
                            AND m.worker_id=json_extract(e.payload_json,'$.worker_id')
                            AND {WORKER_CLOSED_BY} IS NULL
                            AND d.state='waiting'
                            AND d.reason IN ('mention','direct','question'))"
        ),
        params![
            &run,
            only_worker_str,
            BOARD_WORKER_DUE_EVENT,
            Utc::now().to_rfc3339()
        ],
    )?;
    let due_workers: Vec<(String, String)> = tx
        .prepare(&format!(
            "SELECT m.id, m.worker_id
             FROM workflow_board_members m
             WHERE m.run_id=?1
               AND m.role='worker'
               AND (?2 IS NULL OR m.worker_id=?2)
               AND {WORKER_CLOSED_BY} IS NULL
               AND EXISTS(SELECT 1 FROM workflow_board_deliveries d
                          WHERE d.run_id=m.run_id AND d.member_id=m.id
                            AND d.state='waiting' AND d.wakes < 2
                            AND d.reason IN ('mention','direct','question'))
               AND NOT EXISTS(SELECT 1 FROM workflow_journal j
                              WHERE j.run_id=m.run_id AND j.kind='agent_call' AND j.status='started'
                                AND json_extract(j.request_json,'$.worker')=m.worker_id)
               AND NOT EXISTS(SELECT 1 FROM workflow_run_events e
                              WHERE e.run_id=m.run_id AND e.kind=?3 AND e.delivered_at IS NULL
                                AND json_extract(e.payload_json,'$.worker_id')=m.worker_id)
             ORDER BY m.address"
        ))?
        .query_map(
            params![&run, only_worker_str, BOARD_WORKER_DUE_EVENT],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    if due_workers.is_empty() {
        return Ok(false);
    }
    for (member_id, worker_id) in due_workers {
        insert_run_event(
            tx,
            NewWorkflowRunEvent {
                run_id,
                journal_entry_id: Uuid::new_v4(),
                kind: BOARD_WORKER_DUE_EVENT.into(),
                payload: serde_json::json!({
                    "worker_id": worker_id,
                    "member_id": member_id,
                }),
                source_surface: "board".into(),
                source_agent_id: None,
                source_session_id: None,
                source_turn_id: None,
            },
        )?;
        tx.execute(
            "UPDATE workflow_board_deliveries SET wakes=wakes+1
             WHERE run_id=?1 AND member_id=?2 AND state='waiting' AND wakes < 2
               AND reason IN ('mention','direct','question')",
            params![&run, &member_id],
        )?;
    }
    let woken = tx.execute(
        "UPDATE workflow_runs SET wake_at=?2 WHERE id=?1 AND state='parked'",
        params![&run, Utc::now().to_rfc3339()],
    )?;
    Ok(woken == 1)
}

pub(super) fn reconsider_wakes(
    conn: &Connection,
    run_id: Option<Uuid>,
    worker_id: Option<Uuid>,
) -> rusqlite::Result<Vec<Uuid>> {
    let tx = conn.unchecked_transaction()?;
    let mut woken = Vec::new();
    let runs: Vec<Uuid> = match run_id {
        Some(id) => vec![id],
        None => tx
            .prepare(&format!(
                "SELECT b.run_id FROM workflow_boards b
                 JOIN workflow_runs r ON r.id=b.run_id
                 WHERE b.addressed_turns='when_idle' AND NOT ({NEVER_GOES_ON})"
            ))?
            .query_map([], |row| uuid(row.get(0)?))?
            .collect::<rusqlite::Result<_>>()?,
    };
    for id in runs {
        if provision_wakes_for_run(&tx, id, worker_id)? {
            woken.push(id);
        }
    }
    tx.commit()?;
    Ok(woken)
}

/// The run's script takes a request up, once, and is given what was asked.
/// The text comes with this step's result and not with the event, since
/// whoever may read a run sees its events, and only members read its board.
pub(super) fn take_up(
    conn: &Connection,
    run_id: Uuid,
    entry: Uuid,
    post_id: Uuid,
    member_id: Uuid,
    refusal: Option<&'static str>,
) -> rusqlite::Result<BoardResult<WorkflowJournalRecord>> {
    let tx = conn.unchecked_transaction()?;
    let run = run_id.to_string();
    let request: Option<(serde_json::Value, bool)> = tx
        .query_row(
            "SELECT p.discussion_id, swage_mask(opening.title), swage_mask(p.body),
                    swage_mask(d.task), asker.address, m.address,
                    d.answer_post_id IS NOT NULL OR d.state='missed'
             FROM workflow_board_deliveries d
             JOIN workflow_board_posts p ON p.run_id=d.run_id AND p.id=d.post_id
             JOIN workflow_board_posts opening
               ON opening.run_id=p.run_id AND opening.id=p.discussion_id
             JOIN workflow_board_members asker ON asker.run_id=p.run_id AND asker.id=p.author_id
             JOIN workflow_board_members m ON m.run_id=d.run_id AND m.id=d.member_id
             WHERE d.run_id=?1 AND d.post_id=?2 AND d.member_id=?3 AND d.reason='specialist'",
            params![&run, post_id.to_string(), member_id.to_string()],
            |row| {
                Ok((
                    serde_json::json!({
                        "run_id": &run, "post_id": post_id, "member_id": member_id,
                        "discussion_id": row.get::<_, String>(0)?,
                        "title": row.get::<_, String>(1)?,
                        "body": row.get::<_, String>(2)?,
                        "task": row.get::<_, String>(3)?,
                        "asked_by": row.get::<_, String>(4)?,
                        "address": row.get::<_, String>(5)?,
                    }),
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((mut request, settled)) = request else {
        return Ok(Err(BoardRefusal::Missing));
    };
    if settled {
        return Ok(Err(BoardRefusal::AlreadyAnswered));
    }
    if ended(&tx, &run)? {
        return Ok(Err(BoardRefusal::Closed));
    }
    if let Some(reason) = refusal {
        request["refusal"] = reason.into();
    }
    let entry = settle(&tx, &run, entry, request)?;
    tx.commit()?;
    Ok(Ok(entry))
}

/// The function, its first agent or a child workflow has begun. Later ones, and
/// work done over after a restart, leave the time as it is.
pub(super) fn start(
    conn: &Connection,
    run_id: Uuid,
    post_id: Uuid,
    member_id: Uuid,
) -> rusqlite::Result<bool> {
    let started = conn.execute(
        "UPDATE workflow_board_deliveries SET started_at=?4
         WHERE run_id=?1 AND post_id=?2 AND member_id=?3 AND reason='specialist'
           AND state='waiting' AND answer_post_id IS NULL AND started_at IS NULL",
        params![
            run_id.to_string(),
            post_id.to_string(),
            member_id.to_string(),
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(started == 1)
}

/// The requests to specialists still open, taken up or not. A request is on
/// the board as soon as its post is, before the script has heard of it.
pub(super) fn outstanding(
    conn: &Connection,
    run_id: Uuid,
    entry: Uuid,
) -> rusqlite::Result<WorkflowJournalRecord> {
    let tx = conn.unchecked_transaction()?;
    let run = run_id.to_string();
    let requests = tx
        .prepare(
            "SELECT d.post_id, d.member_id FROM workflow_board_deliveries d
             JOIN workflow_board_posts p ON p.run_id=d.run_id AND p.id=d.post_id
             WHERE d.run_id=?1 AND d.reason='specialist' AND d.state='waiting'
               AND d.answer_post_id IS NULL
             ORDER BY p.seq, d.member_id",
        )?
        .query_map([&run], |row| {
            Ok(serde_json::json!({
                "post_id": row.get::<_, String>(0)?,
                "member_id": row.get::<_, String>(1)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let entry = settle(
        &tx,
        &run,
        entry,
        serde_json::json!({ "run_id": &run, "requests": requests }),
    )?;
    tx.commit()?;
    Ok(entry)
}

/// What a specialist found, by the post that gives its short answer. Kept
/// out of a snapshot, which every change on the board reads again.
pub(super) fn findings(
    conn: &Connection,
    run_id: Uuid,
    post_id: Uuid,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT swage_mask(findings) FROM workflow_board_posts
         WHERE run_id=?1 AND id=?2 AND findings IS NOT NULL",
        params![run_id.to_string(), post_id.to_string()],
        |row| row.get(0),
    )
    .optional()
}

pub(super) fn send(
    conn: &Connection,
    post: NewBoardPost,
    enrol: Vec<String>,
) -> rusqlite::Result<BoardResult<BoardPublication>> {
    publish(conn, post, enrol, None)
}

/// A specialist's reply under a request, with what came of it. Whoever asked
/// is sent it as they would be any answer.
pub(super) fn reply_as_specialist(
    conn: &Connection,
    post: NewBoardPost,
    outcome: SpecialistOutcome,
) -> rusqlite::Result<BoardResult<BoardPublication>> {
    publish(conn, post, vec![], Some(outcome))
}

fn publish(
    conn: &Connection,
    post: NewBoardPost,
    enrol: Vec<String>,
    outcome: Option<SpecialistOutcome>,
) -> rusqlite::Result<BoardResult<BoardPublication>> {
    let request = &post.request;
    let tx = conn.unchecked_transaction()?;
    let run = post.run_id.to_string();
    let author = post.author_id.to_string();
    let key = request.request_id.to_string();
    // Masking can change the stored text. Bind the retry to the exact
    // original intent without keeping another copy of its contents.
    let fingerprint =
        Sha512::digest(serde_json::json!([request, enrol, post.source.session_id]).to_string());
    let lookup = || {
        tx.query_row(
            &format!(
                "SELECT {POST_COLUMNS},p.intent_hash FROM workflow_board_posts p
        WHERE p.run_id=?1 AND p.author_id=?2 AND p.request_id=?3"
            ),
            params![run, author, key],
            |r| Ok((read_post(r)?, r.get::<_, Vec<u8>>(12)?)),
        )
    };
    if let Some((original, previous)) = lookup().optional()? {
        // The script's journal checks the full call (including enrolment).
        // Never apply it again, even if a member has left in the meantime.
        if previous != fingerprint[..] {
            return Ok(Err(BoardRefusal::SendIdUsed));
        }
        let journal = if let Some(entry) = post.journal_entry_id {
            Some(tx.query_row(
                &format!(
                    "SELECT {JOURNAL_COLUMNS} FROM workflow_journal
                           WHERE run_id=?1 AND id=?2 AND kind='board' AND status='completed'"
                ),
                params![run, entry.to_string()],
                journal_row,
            )?)
        } else {
            None
        };
        return Ok(Ok(BoardPublication {
            receipt: receipt(&tx, original, true)?,
            journal,
            wake_provisioned: false,
        }));
    }
    if ended(&tx, &run)? {
        return Ok(Err(BoardRefusal::Closed));
    }
    if !available(&tx, &run, &author)? {
        return Ok(Err(BoardRefusal::Missing));
    }

    // Deduplicate explicit targets (Question takes precedence over Mention),
    // and check availability of every recipient before writing anything.
    let mut explicit_order: Vec<Uuid> = Vec::new();
    let mut explicit_is_question: HashMap<Uuid, bool> = HashMap::new();
    let mut work: Vec<(Uuid, &str)> = Vec::new();
    for target in &request.addressed {
        let (member_id, is_question) = match target {
            BoardTarget::Mention { member_id } => (*member_id, false),
            BoardTarget::Question { member_id } => (*member_id, true),
            BoardTarget::Specialist { member_id, task } => {
                let specialist: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workflow_board_members
                     WHERE run_id=?1 AND id=?2 AND role='specialist')",
                    params![&run, member_id.to_string()],
                    |r| r.get(0),
                )?;
                let refusal = if !specialist {
                    "Only a specialist can be asked to start work."
                } else if matches!(request.destination, BoardDestination::Direct) {
                    "Ask a specialist in a discussion, where everyone on the board can use what it finds."
                } else if task.trim().is_empty() {
                    "Say what the specialist should do."
                } else if work.iter().any(|(asked, _)| asked == member_id) {
                    crate::model::DUPLICATE_SPECIALIST
                } else {
                    work.push((*member_id, task.as_str()));
                    continue;
                };
                return Ok(Err(BoardRefusal::InvalidTarget(refusal)));
            }
        };
        if member_id == post.author_id {
            return Ok(Err(BoardRefusal::InvalidTarget(
                "You cannot address yourself.",
            )));
        }
        let info: Option<(String, String, Option<String>)> = tx
            .query_row(
                &format!(
                    "SELECT m.address, m.role, {WORKER_CLOSED_BY}
                     FROM workflow_board_members m
                     WHERE m.run_id=?1 AND m.id=?2"
                ),
                params![&run, member_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((address, role, closed_by)) = info else {
            return Ok(Err(BoardRefusal::UnavailableRecipient(
                member_id.to_string(),
            )));
        };
        if role == "specialist" {
            return Ok(Err(BoardRefusal::InvalidTarget(
                "A specialist starts work when asked to. It can't be mentioned or asked a question.",
            )));
        }
        if !matches!(role.as_str(), "operator" | "worker") || closed_by.is_some() {
            return Ok(Err(BoardRefusal::UnavailableRecipient(address)));
        }
        if let Some(existing) = explicit_is_question.get_mut(&member_id) {
            *existing |= is_question;
        } else {
            explicit_order.push(member_id);
            explicit_is_question.insert(member_id, is_question);
        }
    }

    let id = Uuid::new_v4().to_string();
    let (discussion, title) = match &request.destination {
        BoardDestination::Open { title }
            if request.reply_to.is_none() && request.answers.is_none() =>
        {
            (Some(id.clone()), Some(title.as_str()))
        }
        BoardDestination::Discussion { discussion_id } if enrol.is_empty() => {
            let root = discussion_id.to_string();
            if !valid_link(&tx, &run, &root, &root)? {
                return Ok(Err(BoardRefusal::Missing));
            }
            if let Some(parent) = request.reply_to
                && !valid_link(&tx, &run, &root, &parent.to_string())?
            {
                return Ok(Err(BoardRefusal::Missing));
            }
            (Some(root), None)
        }
        BoardDestination::Direct if enrol.is_empty() => {
            if explicit_order.len() != 1 {
                return Ok(Err(BoardRefusal::InvalidTarget(
                    "A private message goes to one member.",
                )));
            }
            let recipient = explicit_order[0].to_string();
            if let Some(parent) = request.reply_to {
                let parent_id = parent.to_string();
                let parent_info: Option<(Option<String>, String)> = tx
                    .query_row(
                        "SELECT discussion_id, author_id FROM workflow_board_posts
                         WHERE run_id=?1 AND id=?2",
                        params![&run, &parent_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((parent_discussion, parent_author)) = parent_info else {
                    return Ok(Err(BoardRefusal::Missing));
                };
                if parent_discussion.is_none() {
                    // Private link: must be between the exact same two correspondents.
                    let same_pair: bool = if parent_author == author {
                        tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM workflow_board_deliveries
                             WHERE run_id=?1 AND post_id=?2 AND member_id=?3)",
                            params![&run, &parent_id, &recipient],
                            |r| r.get(0),
                        )?
                    } else if parent_author == recipient {
                        tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM workflow_board_deliveries
                             WHERE run_id=?1 AND post_id=?2 AND member_id=?3)",
                            params![&run, &parent_id, &author],
                            |r| r.get(0),
                        )?
                    } else {
                        false
                    };
                    if !same_pair {
                        return Ok(Err(BoardRefusal::Missing));
                    }
                }
            }
            (None, None)
        }
        _ => return Ok(Err(BoardRefusal::Missing)),
    };

    // Validate explicit answer linkage before writing anything. Work that
    // failed is settled by a reply that does not claim to be its answer.
    let settled = match outcome {
        Some(SpecialistOutcome::Failed) => request.reply_to,
        _ => request.answers,
    };
    let answered_asker: Option<Uuid> = if let Some(question_id) = settled {
        let q_row: Option<(String, Option<String>, String, bool)> = tx
            .query_row(
                "SELECT p.author_id, p.discussion_id, d.reason,
                        d.answer_post_id IS NOT NULL OR (d.reason='specialist' AND d.state='missed')
                 FROM workflow_board_posts p
                 JOIN workflow_board_deliveries d
                   ON d.run_id=p.run_id AND d.post_id=p.id AND d.member_id=?3
                 WHERE p.run_id=?1 AND p.id=?2",
                params![&run, question_id.to_string(), &author],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((q_author, q_discussion, q_reason, already_settled)) = q_row else {
            return Ok(Err(BoardRefusal::InvalidTarget(
                "Only a member a question was put to can answer it.",
            )));
        };
        if q_reason
            != (if outcome.is_some() {
                "specialist"
            } else {
                "question"
            })
        {
            return Ok(Err(BoardRefusal::InvalidTarget(
                "That post does not ask you for an answer.",
            )));
        }
        if already_settled {
            return Ok(Err(BoardRefusal::AlreadyAnswered));
        }
        let q_author_id = uuid(q_author)?;
        match (&q_discussion, &discussion) {
            (Some(q_disc), Some(ans_disc)) if q_disc == ans_disc => Some(q_author_id),
            (Some(_), _) => {
                return Ok(Err(BoardRefusal::InvalidTarget(
                    "Answer a public question in its discussion.",
                )));
            }
            (None, None) if explicit_order.first() == Some(&q_author_id) => Some(q_author_id),
            (None, _) => {
                return Ok(Err(BoardRefusal::InvalidTarget(
                    "Answer a private question in private, to the member who asked it.",
                )));
            }
        }
    } else {
        None
    };

    let source = serde_json::json!(post.source).to_string();
    let now = Utc::now().to_rfc3339();
    tx.execute(
        "INSERT INTO workflow_board_posts(run_id,id,seq,author_id,source_json,request_id,discussion_id,reply_to_id,title,body,posted_at,intent_hash,findings)
         VALUES(?1,?2,(SELECT COALESCE(MAX(seq),0)+1 FROM workflow_board_posts WHERE run_id=?1),?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            run,
            id,
            author,
            source,
            key,
            discussion,
            request.reply_to.map(|p| p.to_string()),
            title,
            request.body,
            now,
            &fingerprint[..],
            match &outcome {
                Some(SpecialistOutcome::Answered { findings }) => findings.as_deref(),
                _ => None,
            }
        ],
    )?;

    if let Some(question_id) = request.answers {
        tx.execute(
            "UPDATE workflow_board_deliveries SET answer_post_id=?4
             WHERE run_id=?1 AND post_id=?2 AND member_id=?3 AND answer_post_id IS NULL",
            params![&run, question_id.to_string(), &author, &id],
        )?;
    }
    if let (Some(SpecialistOutcome::Failed), Some(request_id)) = (&outcome, settled) {
        tx.execute(
            "UPDATE workflow_board_deliveries SET state='missed', missed_reason=?4
             WHERE run_id=?1 AND post_id=?2 AND member_id=?3",
            params![&run, request_id.to_string(), &author, &request.body],
        )?;
    }

    if title.is_some() {
        let discussion_id = discussion.as_deref().expect("opening has discussion_id");
        subscribe(&tx, &run, discussion_id, &author, true, &source)?;
        let mut seen = HashSet::new();
        for (index, address) in enrol.into_iter().enumerate() {
            let member: Option<String> = tx
                .query_row(
                    "SELECT id FROM workflow_board_members
                     WHERE run_id=?1 AND address=?2 AND role IN ('operator','worker')",
                    params![&run, address],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(member) = member else {
                return Ok(Err(BoardRefusal::UnknownFollower(index + 1)));
            };
            if !available(&tx, &run, &member)? {
                return Ok(Err(BoardRefusal::UnknownFollower(index + 1)));
            }
            if seen.insert(member.clone()) {
                subscribe(&tx, &run, discussion_id, &member, true, &source)?;
            }
        }
    }

    // Build deduplicated delivery rows for this post: Question > Mention/Direct > Following.
    let mut delivered: HashSet<Uuid> = HashSet::new();
    let is_direct = discussion.is_none();
    for member_id in &explicit_order {
        let reason = if explicit_is_question[member_id] {
            "question"
        } else if is_direct {
            "direct"
        } else {
            "mention"
        };
        delivered.insert(*member_id);
        tx.execute(
            "INSERT INTO workflow_board_deliveries(run_id,post_id,member_id,reason,state,inbox_at)
             SELECT run_id,?2,id,?4,CASE role WHEN 'operator' THEN 'inbox' ELSE 'waiting' END,
                    CASE role WHEN 'operator' THEN ?5 END
             FROM workflow_board_members WHERE run_id=?1 AND id=?3 AND role IN ('operator','worker')",
            params![&run, &id, member_id.to_string(), reason, &now],
        )?;
    }

    // The work due is saved with the post that asks for it, so a restart
    // finds both or neither, and a repeated send asks for nothing more.
    for (member_id, task) in &work {
        delivered.insert(*member_id);
        tx.execute(
            "INSERT INTO workflow_board_deliveries(run_id,post_id,member_id,reason,task,state)
             VALUES(?1,?2,?3,'specialist',?4,'waiting')",
            params![&run, &id, member_id.to_string(), task],
        )?;
        insert_run_event(
            &tx,
            NewWorkflowRunEvent {
                run_id: post.run_id,
                journal_entry_id: Uuid::new_v4(),
                kind: BOARD_SPECIALIST_REQUESTED_EVENT.into(),
                payload: serde_json::json!({"post_id": &id, "member_id": member_id}),
                source_surface: "board".into(),
                source_agent_id: post.source.agent_id.clone(),
                source_session_id: post.source.session_id,
                source_turn_id: post.source.turn_id,
            },
        )?;
    }

    // When answering a public question, make sure the asker gets notified even
    // if they do not follow the discussion (without failing if they closed).
    if let (Some(_), Some(asker_id)) = (&discussion, answered_asker)
        && asker_id != post.author_id
        && delivered.insert(asker_id)
    {
        let asker_str = asker_id.to_string();
        let asker_info: Option<(String, Option<String>)> = tx
            .query_row(
                &format!(
                    "SELECT m.role, {WORKER_CLOSED_BY}
                     FROM workflow_board_members m
                     WHERE m.run_id=?1 AND m.id=?2"
                ),
                params![&run, &asker_str],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((role, closed_by)) = asker_info
            && matches!(role.as_str(), "operator" | "worker")
        {
            if closed_by.is_some() {
                tx.execute(
                    "INSERT INTO workflow_board_deliveries
                     (run_id,post_id,member_id,reason,state,missed_reason)
                     VALUES(?1,?2,?3,'mention','missed',?4)",
                    params![
                        &run,
                        &id,
                        &asker_str,
                        "The worker closed before receiving this post."
                    ],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO workflow_board_deliveries(run_id,post_id,member_id,reason,state,inbox_at)
                     SELECT run_id,?2,id,'mention',CASE role WHEN 'operator' THEN 'inbox' ELSE 'waiting' END,
                            CASE role WHEN 'operator' THEN ?4 END
                     FROM workflow_board_members WHERE run_id=?1 AND id=?3",
                    params![&run, &id, &asker_str, &now],
                )?;
            }
        }
    }

    // The script authors openings but has no inbox or turns.
    if let Some(discussion_id) = &discussion {
        for follower in followers(&tx, &run, Some(discussion_id))? {
            if follower.member_id == post.author_id || !delivered.insert(follower.member_id) {
                continue;
            }
            tx.execute(
                "INSERT INTO workflow_board_deliveries(run_id,post_id,member_id,reason,state,inbox_at)
                 SELECT run_id,?2,id,'following',CASE role WHEN 'operator' THEN 'inbox' ELSE 'waiting' END,
                        CASE role WHEN 'operator' THEN ?4 END
                 FROM workflow_board_members WHERE run_id=?1 AND id=?3 AND role IN ('operator','worker')",
                params![&run, &id, follower.member_id.to_string(), &now],
            )?;
        }
    }

    let mut wake_provisioned = provision_wakes_for_run(&tx, post.run_id, None)?;
    if !work.is_empty() {
        wake_provisioned |= tx.execute(
            "UPDATE workflow_runs SET wake_at=?2 WHERE id=?1 AND state='parked'",
            params![&run, &now],
        )? == 1;
    }
    let receipt = receipt(&tx, lookup()?.0, false)?;
    let journal = if let Some(entry) = post.journal_entry_id {
        Some(settle(
            &tx,
            &run,
            entry,
            serde_json::json!({
                "run_id":run, "discussion_id":discussion, "post_id":id
            }),
        )?)
    } else {
        None
    };
    tx.commit()?;
    Ok(Ok(BoardPublication {
        receipt,
        journal,
        wake_provisioned,
    }))
}

// Turn admission refreshes agent_call_scope on every continuation. Only
// the journalled call can identify its held worker. Merely continuing an
// old session after close conveys no membership.
const WORKER_CALL: &str = "FROM sessions s
    JOIN workflow_journal j ON j.run_id=s.origin_source_id
      AND j.id=json_extract(s.metadata_json,'$.agent_call_scope')
    JOIN workflow_board_members m ON m.run_id=j.run_id
      AND m.worker_id=json_extract(j.request_json,'$.worker')
    WHERE s.origin_kind='workflow_worker' AND j.kind='agent_call' AND j.status='started'";

pub(super) fn worker(
    conn: &Connection,
    session_id: Uuid,
) -> rusqlite::Result<Option<(Uuid, Uuid)>> {
    conn.prepare_cached(&format!(
        "SELECT m.run_id,m.worker_id {WORKER_CALL} AND s.id=?1 AND {WORKER_CLOSED_BY} IS NULL"
    ))?
    .query_row([session_id.to_string()], |r| {
        Ok((uuid(r.get(0)?)?, uuid(r.get(1)?)?))
    })
    .optional()
}

/// Judge by when a message was sent, not by its receipt: a receipt can come
/// late or never, and the message may have been read all the same. An agent is
/// a correspondent only while the run can go on: a run that was interrupted
/// for good keeps its unfinished calls open, and one of those is no turn.
pub(super) fn private_replies(
    conn: &Connection,
    run_ids: &str,
    reader: Option<Uuid>,
) -> rusqlite::Result<HashSet<Uuid>> {
    conn.prepare_cached(&format!(
        "SELECT reply.id FROM workflow_journal reply
         JOIN workflow_board_members author ON author.run_id=reply.run_id
           AND author.worker_id=json_extract(reply.request_json,'$.worker')
         WHERE reply.run_id IN (SELECT value FROM json_each(?1))
           AND reply.kind='agent_call' AND reply.status='completed'
           AND EXISTS (
             SELECT 1 FROM workflow_board_posts p
             JOIN workflow_board_deliveries d ON d.run_id=p.run_id AND d.post_id=p.id
             WHERE p.run_id=reply.run_id AND p.discussion_id IS NULL
               AND p.posted_at<=reply.completed_at
               AND author.id IN (p.author_id, d.member_id)
               AND NOT EXISTS (
                 SELECT 1 FROM workflow_board_members r
                 WHERE r.run_id=p.run_id AND r.id IN (p.author_id, d.member_id)
                   AND CASE WHEN ?2 IS NULL THEN r.role='operator'
                       ELSE r.id=(SELECT m.id {WORKER_CALL} AND s.id=?2
                         AND NOT EXISTS (SELECT 1 FROM workflow_runs r
                                         WHERE r.id=m.run_id AND {NEVER_GOES_ON})) END))"
    ))?
    .query_map(params![run_ids, reader.map(|id| id.to_string())], |row| {
        uuid(row.get(0)?)
    })?
    .collect()
}

pub(super) fn worker_settings(
    conn: &Connection,
    run_id: Uuid,
) -> rusqlite::Result<Vec<BoardWorkerSettings>> {
    conn.prepare_cached(&format!(
        "SELECT m.worker_id, json_extract(o.result_json,'$.creation'),
                (SELECT json_extract(j.result_json,'$.session_id') FROM workflow_journal j
                 WHERE j.run_id=m.run_id AND j.kind='agent_call' AND j.status='completed'
                   AND json_extract(j.request_json,'$.worker')=m.worker_id
                 ORDER BY j.seq DESC LIMIT 1)
         FROM workflow_board_members m
         JOIN workflow_journal o ON o.run_id=m.run_id AND o.id=m.worker_id
         WHERE m.run_id=?1 AND {WORKER_CLOSED_BY} IS NULL"
    ))?
    .query_map([run_id.to_string()], |row| {
        Ok(BoardWorkerSettings {
            worker_id: uuid(row.get(0)?)?,
            creation: serde_json::from_str(&row.get::<_, String>(1)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
            session_id: row.get::<_, Option<String>>(2)?.map(uuid).transpose()?,
        })
    })?
    .collect()
}

mod evidence;
pub(in crate::sqlite) use evidence::record_deliveries;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        NewWorkflowJournalIntent, SqliteStorage, TopicStore, WorkflowStore,
        fixtures::new_workflow_run,
    };

    fn source() -> WorkflowRunEventSource {
        WorkflowRunEventSource {
            surface: "operator".into(),
            session_id: None,
            turn_id: None,
            agent_id: None,
            agent_display_name: None,
        }
    }

    async fn setup_board(
        storage: &SqliteStorage,
        addressed_turns: AddressedTurns,
    ) -> (Uuid, Uuid, Uuid, Uuid, Uuid, Uuid) {
        let topic = storage.general_scope().await.unwrap();
        let run = storage
            .create_workflow_run(new_workflow_run(topic.id))
            .await
            .unwrap();
        let open_worker = async |seq| {
            storage
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id: run.id,
                    seq,
                    kind: "worker".into(),
                    args_hash: format!("open-{seq}"),
                    request: serde_json::json!({"action": "open"}),
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
                .unwrap()
                .id
        };
        let w1 = open_worker(1).await;
        let w2 = open_worker(2).await;
        let opening = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq: 3,
                kind: "board".into(),
                args_hash: "board".into(),
                request: serde_json::json!({"action": "open"}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .unwrap()
            .id;
        let op_id = Uuid::new_v4();
        let writer_id = Uuid::new_v4();
        let dev_id = Uuid::new_v4();
        storage
            .open_workflow_board(
                opening,
                BoardDirectory {
                    run_id: run.id,
                    addressed_turns,
                    members: vec![
                        BoardMember {
                            id: op_id,
                            address: "operator".into(),
                            responsibility: "Person".into(),
                            role: BoardRole::Operator,
                            available: true,
                            cannot_post: false,
                        },
                        BoardMember {
                            id: writer_id,
                            address: "writer".into(),
                            responsibility: "Draft copy".into(),
                            role: BoardRole::Worker { worker_id: w1 },
                            available: true,
                            cannot_post: false,
                        },
                        BoardMember {
                            id: dev_id,
                            address: "workflow".into(),
                            responsibility: "Implementation".into(),
                            role: BoardRole::Worker { worker_id: w2 },
                            available: true,
                            cannot_post: false,
                        },
                    ],
                },
            )
            .await
            .unwrap();
        (run.id, op_id, writer_id, dev_id, w1, w2)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn direct_messages_stay_private_and_questions_link_answers() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (run, op, writer, dev, _w1, _w2) =
            setup_board(&storage, AddressedTurns::NextTurn).await;

        // Open a public discussion; only op follows.
        let opened = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: op,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Open {
                            title: "Fields".into(),
                        },
                        body: "What happens if the last field is missing?".into(),
                        addressed: vec![BoardTarget::Question { member_id: dev }],
                        reply_to: None,
                        answers: None,
                    },
                },
                vec![],
            )
            .await
            .unwrap()
            .unwrap()
            .receipt;
        assert_eq!(opened.goes_to, vec!["workflow"]);
        assert_eq!(opened.deliveries.len(), 1);
        assert_eq!(opened.deliveries[0].reason, BoardDeliveryReason::Question);

        // Writer sends a private direct question to dev linking the public post.
        let dm = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: writer,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Direct,
                        body: "Can we default it to null?".into(),
                        addressed: vec![BoardTarget::Question { member_id: dev }],
                        reply_to: Some(opened.post.id),
                        answers: None,
                    },
                },
                vec![],
            )
            .await
            .unwrap()
            .unwrap()
            .receipt;
        assert_eq!(dm.goes_to, vec!["workflow"]);
        assert_eq!(dm.deliveries[0].reason, BoardDeliveryReason::Question);

        // Correspondents see the DM; operator (third party) does NOT.
        let op_view = storage.board_snapshot_for(run, Some(op)).await.unwrap();
        assert_eq!(op_view.posts.len(), 1);
        let writer_view = storage.board_snapshot_for(run, Some(writer)).await.unwrap();
        assert_eq!(writer_view.posts.len(), 2);
        let dev_view = storage.board_snapshot_for(run, Some(dev)).await.unwrap();
        assert_eq!(dev_view.posts.len(), 2);

        // Writer cannot answer a question addressed to dev.
        let wrong_answerer = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: writer,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Discussion {
                            discussion_id: opened.post.id,
                        },
                        body: "Jumping in".into(),
                        addressed: vec![],
                        reply_to: Some(opened.post.id),
                        answers: Some(opened.post.id),
                    },
                },
                vec![],
            )
            .await
            .unwrap();
        assert!(matches!(
            wrong_answerer,
            Err(BoardRefusal::InvalidTarget(_))
        ));

        // Dev answers the direct question via Direct message back to writer.
        let dm_ans = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: dev,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Direct,
                        body: "Yes, default it to null.".into(),
                        addressed: vec![BoardTarget::Mention { member_id: writer }],
                        reply_to: Some(dm.post.id),
                        answers: Some(dm.post.id),
                    },
                },
                vec![],
            )
            .await
            .unwrap()
            .unwrap()
            .receipt;
        assert_eq!(dm_ans.post.post.answers, Some(dm.post.id));

        // Answering the same question a second time with a new request_id is refused.
        let dup_ans = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: dev,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Direct,
                        body: "Second answer".into(),
                        addressed: vec![BoardTarget::Mention { member_id: writer }],
                        reply_to: Some(dm.post.id),
                        answers: Some(dm.post.id),
                    },
                },
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(dup_ans.unwrap_err(), BoardRefusal::AlreadyAnswered);

        // Dev answers the public question in the discussion; op left the
        // discussion first, yet still receives the answer!
        storage
            .set_board_following(
                run,
                op,
                BoardFollowRequest {
                    discussion_id: opened.post.id,
                    following: false,
                },
                source(),
            )
            .await
            .unwrap()
            .unwrap();
        let pub_ans = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: dev,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Discussion {
                            discussion_id: opened.post.id,
                        },
                        body: "Missing fields default to null.".into(),
                        addressed: vec![],
                        reply_to: Some(opened.post.id),
                        answers: Some(opened.post.id),
                    },
                },
                vec![],
            )
            .await
            .unwrap()
            .unwrap()
            .receipt;
        assert_eq!(pub_ans.goes_to, vec!["operator"]);
        assert_eq!(pub_ans.post.post.answers, Some(opened.post.id));
        let op_after = storage.board_snapshot_for(run, Some(op)).await.unwrap();
        let q_delivery = op_after
            .deliveries
            .iter()
            .find(|d| d.post_id == opened.post.id && d.member_id == dev)
            .unwrap();
        assert_eq!(q_delivery.answer_post_id, Some(pub_ans.post.id));
        // Neither addressing nor replying enrolled dev as a follower.
        assert!(op_after.followers.is_empty());

        // A worker takes no request meant for a specialist.
        let spec = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: op,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Discussion {
                            discussion_id: opened.post.id,
                        },
                        body: "Check specs".into(),
                        addressed: vec![BoardTarget::Specialist {
                            member_id: dev,
                            task: "check".into(),
                        }],
                        reply_to: None,
                        answers: None,
                    },
                },
                vec![],
            )
            .await
            .unwrap();
        assert!(matches!(spec, Err(BoardRefusal::InvalidTarget(_))));
    }

    fn discussion_post(run: Uuid, author: Uuid, discussion_id: Uuid, body: &str) -> NewBoardPost {
        NewBoardPost {
            run_id: run,
            journal_entry_id: None,
            author_id: author,
            source: source(),
            request: BoardPostRequest {
                request_id: Uuid::new_v4(),
                destination: BoardDestination::Discussion { discussion_id },
                body: body.into(),
                addressed: vec![],
                reply_to: None,
                answers: None,
            },
        }
    }

    /// A board with `@research` on it, and a discussion the operator opened
    /// and has since left, which the writer follows.
    async fn setup_research(storage: &SqliteStorage) -> (Uuid, Uuid, Uuid, Uuid, Uuid) {
        let (run, op, writer, _, _, _) = setup_board(storage, AddressedTurns::NextTurn).await;
        let research = Uuid::new_v4();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO workflow_board_members (run_id,id,address,responsibility,role)
                     VALUES (?1,?2,'research','Looks things up','specialist')",
                    params![run.to_string(), research.to_string()],
                )
            })
            .await
            .unwrap();
        let mut opening = discussion_post(run, op, Uuid::nil(), "Which parser should we use?");
        opening.request.destination = BoardDestination::Open {
            title: "Parser".into(),
        };
        let discussion = storage
            .send_board_post(opening, vec!["writer".into()])
            .await
            .unwrap()
            .unwrap()
            .receipt
            .post
            .id;
        storage
            .set_board_following(
                run,
                op,
                BoardFollowRequest {
                    discussion_id: discussion,
                    following: false,
                },
                source(),
            )
            .await
            .unwrap()
            .unwrap();
        (run, op, writer, research, discussion)
    }

    fn asking(run: Uuid, author: Uuid, discussion: Uuid, research: Uuid) -> NewBoardPost {
        let mut post = discussion_post(run, author, discussion, "Other implementations?");
        post.request.addressed = vec![BoardTarget::Specialist {
            member_id: research,
            task: "Compare three other parsers".into(),
        }];
        post
    }

    async fn take_entry(storage: &SqliteStorage, run: Uuid, seq: u64) -> Uuid {
        storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run,
                seq,
                kind: "board".into(),
                args_hash: format!("take-{seq}"),
                request: serde_json::json!({"action": "take_request"}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .unwrap()
            .id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_to_a_specialist_is_one_job_with_one_answer_for_everyone() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (run, op, writer, research, discussion) = setup_research(&storage).await;

        // Its name in a post, quoted or not, asks for nothing.
        storage
            .send_board_post(
                discussion_post(run, writer, discussion, "> @research look into this"),
                vec![],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            storage
                .list_pending_workflow_run_events(run)
                .await
                .unwrap()
                .is_empty()
        );

        // Asking wakes a parked run once, however often the send is retried.
        storage
            .set_workflow_run_parked(run, Utc::now() + chrono::Duration::hours(1))
            .await
            .unwrap();
        let post = asking(run, op, discussion, research);
        let asked = storage
            .send_board_post(post.clone(), vec![])
            .await
            .unwrap()
            .unwrap();
        assert!(asked.wake_provisioned);
        let asked = asked.receipt.post.id;
        assert!(
            storage
                .send_board_post(post, vec![])
                .await
                .unwrap()
                .unwrap()
                .receipt
                .already_sent
        );
        let events = storage.list_pending_workflow_run_events(run).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, BOARD_SPECIALIST_REQUESTED_EVENT);
        assert_eq!(
            events[0].payload,
            serde_json::json!({"post_id": asked, "member_id": research})
        );
        // A wait that clears everything waiting leaves the request for the
        // loop that serves it.
        storage
            .mark_workflow_run_events_delivered(run, events[0].seq, 1)
            .await
            .unwrap();
        assert_eq!(
            storage
                .list_pending_workflow_run_events(run)
                .await
                .unwrap()
                .len(),
            1
        );

        let state = async || {
            storage
                .board_snapshot_for(run, Some(writer))
                .await
                .unwrap()
                .deliveries
                .into_iter()
                .find(|d| d.post_id == asked && d.member_id == research)
                .unwrap()
        };
        assert!(matches!(
            state().await.delivery,
            BoardDeliveryState::Waiting
        ));

        // Open from the moment it is posted until it has its answer.
        let open = async |seq| {
            let entry = take_entry(&storage, run, seq).await;
            let entry = storage
                .outstanding_board_requests(run, entry)
                .await
                .unwrap();
            entry.result.unwrap()["requests"].clone()
        };
        let still_open = serde_json::json!([{"post_id": asked, "member_id": research}]);
        assert_eq!(open(20).await, still_open);

        let entry = take_entry(&storage, run, 10).await;
        let taken = storage
            .take_up_board_request(run, entry, asked, research, None)
            .await
            .unwrap()
            .unwrap();
        let request = taken.result.unwrap();
        assert_eq!(request["task"], "Compare three other parsers");
        assert_eq!(request["asked_by"], "operator");
        assert_eq!(request["title"], "Parser");
        // The script has it, and nobody is at work on it yet.
        assert!(matches!(
            state().await.delivery,
            BoardDeliveryState::Waiting
        ));
        let start = async || {
            storage
                .start_board_request(run, asked, research)
                .await
                .unwrap()
        };
        assert!(start().await);
        let working = state().await.delivery;
        assert!(matches!(working, BoardDeliveryState::Working { .. }));
        // A second agent on the same request is no new beginning.
        assert!(!start().await);
        assert_eq!(
            serde_json::json!(state().await.delivery),
            serde_json::json!(working)
        );
        assert_eq!(open(21).await, still_open);

        let mut reply = discussion_post(run, research, discussion, "Two are worth a look.");
        reply.request.reply_to = Some(asked);
        reply.request.answers = Some(asked);
        let found = SpecialistOutcome::Answered {
            findings: Some("# Sources\n\nAll of them.".into()),
        };
        let answer = storage
            .reply_as_specialist(reply.clone(), found.clone())
            .await
            .unwrap()
            .unwrap()
            .receipt;
        // The asker left the discussion and is sent the answer all the same.
        assert_eq!(answer.goes_to, vec!["operator", "writer"]);
        assert_eq!(answer.post.post.answers, Some(asked));
        assert_eq!(answer.post.findings_chars, Some(23));
        assert_eq!(state().await.answer_post_id, Some(answer.post.id));
        assert_eq!(open(22).await, serde_json::json!([]));
        assert_eq!(
            storage
                .board_findings(run, answer.post.id)
                .await
                .unwrap()
                .as_deref(),
            Some("# Sources\n\nAll of them.")
        );
        assert_eq!(storage.board_findings(run, asked).await.unwrap(), None);

        // The same reply again is the same reply. Another is refused, and
        // the finished request cannot be taken up again.
        assert_eq!(
            storage
                .reply_as_specialist(reply.clone(), found.clone())
                .await
                .unwrap()
                .unwrap()
                .receipt
                .post
                .id,
            answer.post.id
        );
        reply.request.request_id = Uuid::new_v4();
        assert_eq!(
            storage
                .reply_as_specialist(reply, found)
                .await
                .unwrap()
                .unwrap_err(),
            BoardRefusal::AlreadyAnswered
        );
        let again = take_entry(&storage, run, 11).await;
        assert!(matches!(
            storage
                .take_up_board_request(run, again, asked, research, None)
                .await
                .unwrap(),
            Err(BoardRefusal::AlreadyAnswered)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_a_specialist_cannot_finish_tells_the_asker_why() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (run, op, _, research, discussion) = setup_research(&storage).await;
        let ask = async || {
            storage
                .send_board_post(asking(run, op, discussion, research), vec![])
                .await
                .unwrap()
                .unwrap()
                .receipt
                .post
                .id
        };
        let failing = ask().await;
        let unstarted = ask().await;

        let mut reply = discussion_post(run, research, discussion, "The search site is down.");
        reply.request.reply_to = Some(failing);
        let told = storage
            .reply_as_specialist(reply, SpecialistOutcome::Failed)
            .await
            .unwrap()
            .unwrap()
            .receipt;
        assert_eq!(told.goes_to, vec!["operator", "writer"]);
        assert_eq!(told.post.post.answers, None);

        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE workflow_runs SET state='cancelled' WHERE id=?1",
                    [run.to_string()],
                )
            })
            .await
            .unwrap();
        let board = storage.board_snapshot_for(run, Some(op)).await.unwrap();
        let reason = |post: Uuid| {
            let delivery = board
                .deliveries
                .iter()
                .find(|d| d.post_id == post && d.member_id == research)
                .unwrap();
            match &delivery.delivery {
                BoardDeliveryState::Missed { reason } => reason.clone(),
                other => panic!("expected the request to have failed, not {other:?}"),
            }
        };
        assert_eq!(reason(failing), "The search site is down.");
        assert_eq!(
            reason(unstarted),
            "The run ended before this work was started."
        );
        // Work that was waiting when the run stopped is not begun.
        let entry = take_entry(&storage, run, 10).await;
        assert!(matches!(
            storage
                .take_up_board_request(run, entry, unstarted, research, None)
                .await
                .unwrap(),
            Err(BoardRefusal::Closed)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_specialist_is_asked_for_work_openly_or_not_at_all() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (run, op, _, research, discussion) = setup_research(&storage).await;
        let mut posts = vec![];
        for target in [
            BoardTarget::Mention {
                member_id: research,
            },
            BoardTarget::Question {
                member_id: research,
            },
            BoardTarget::Specialist {
                member_id: research,
                task: "  ".into(),
            },
        ] {
            let mut post = asking(run, op, discussion, research);
            post.request.addressed = vec![target];
            posts.push(post);
        }
        let mut private = asking(run, op, discussion, research);
        private.request.destination = BoardDestination::Direct;
        posts.push(private);
        let mut twice = asking(run, op, discussion, research);
        twice.request.addressed.push(BoardTarget::Specialist {
            member_id: research,
            task: "And another".into(),
        });
        posts.push(twice);
        for post in posts {
            assert!(matches!(
                storage.send_board_post(post, vec![]).await.unwrap(),
                Err(BoardRefusal::InvalidTarget(_))
            ));
        }
        assert!(
            storage
                .list_pending_workflow_run_events(run)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closed_recipient_refuses_send_and_when_idle_wakes_once_per_batch() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (run, op, writer, dev, w1, w2) = setup_board(&storage, AddressedTurns::WhenIdle).await;

        // Park the run as if awaiting board.worker_due.
        storage
            .set_workflow_run_parked(run, Utc::now() + chrono::Duration::hours(1))
            .await
            .unwrap();

        // Mark dev as busy (started agent_call).
        let dev_call = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run,
                seq: 10,
                kind: "agent_call".into(),
                args_hash: "busy-dev".into(),
                request: serde_json::json!({"worker": w2}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .unwrap();

        // Addressing busy dev emits NO wake event yet.
        let sent_to_busy = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: op,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Direct,
                        body: "Question while busy".into(),
                        addressed: vec![BoardTarget::Question { member_id: dev }],
                        reply_to: None,
                        answers: None,
                    },
                },
                vec![],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!sent_to_busy.wake_provisioned);
        assert!(
            storage
                .list_pending_workflow_run_events(run)
                .await
                .unwrap()
                .is_empty()
        );

        // Addressing idle writer emits ONE board.worker_due wake and wakes the parked run.
        let sent_to_idle = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: op,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Direct,
                        body: "First question to idle writer".into(),
                        addressed: vec![BoardTarget::Question { member_id: writer }],
                        reply_to: None,
                        answers: None,
                    },
                },
                vec![],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(sent_to_idle.wake_provisioned);
        // Second message while wake is still pending emits no duplicate wake.
        let second_to_idle = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: op,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Direct,
                        body: "Second question to idle writer".into(),
                        addressed: vec![BoardTarget::Mention { member_id: writer }],
                        reply_to: None,
                        answers: None,
                    },
                },
                vec![],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!second_to_idle.wake_provisioned);
        let events = storage.list_pending_workflow_run_events(run).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, BOARD_WORKER_DUE_EVENT);
        assert_eq!(events[0].payload["worker_id"], w1.to_string());

        // When dev's turn finishes without reading the waiting question,
        // reconsider_board_wakes emits ONE board.worker_due for dev.
        storage
            .complete_workflow_journal_entry(dev_call.id, serde_json::json!({"ok": true}))
            .await
            .unwrap();
        let woken = storage
            .reconsider_board_wakes(Some(run), Some(w2))
            .await
            .unwrap();
        assert_eq!(woken, vec![run]);
        let events = storage.list_pending_workflow_run_events(run).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].payload["worker_id"], w2.to_string());

        // Closing writer marks it unavailable in the directory and refuses new sends to it.
        let close_w1 = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run,
                seq: 11,
                kind: "worker".into(),
                args_hash: "close-w1".into(),
                request: serde_json::json!({"action": "close", "worker_id": w1, "closed_by": "script"}),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .unwrap();
        storage
            .complete_workflow_journal_entry(close_w1.id, serde_json::json!({"closed": true}))
            .await
            .unwrap();
        let dir = storage.workflow_board(run).await.unwrap().unwrap();
        let writer_member = dir.members.iter().find(|m| m.id == writer).unwrap();
        assert!(!writer_member.available);
        let refused = storage
            .send_board_post(
                NewBoardPost {
                    run_id: run,
                    journal_entry_id: None,
                    author_id: op,
                    source: source(),
                    request: BoardPostRequest {
                        request_id: Uuid::new_v4(),
                        destination: BoardDestination::Open {
                            title: "Too late".into(),
                        },
                        body: "Ping both".into(),
                        addressed: vec![
                            BoardTarget::Mention { member_id: dev },
                            BoardTarget::Mention { member_id: writer },
                        ],
                        reply_to: None,
                        answers: None,
                    },
                },
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(
            refused.unwrap_err(),
            BoardRefusal::UnavailableRecipient("writer".into())
        );
        // Nothing was posted to dev either!
        let board = storage.board_snapshot(run).await.unwrap();
        assert!(!board.posts.iter().any(|p| p.post.body == "Ping both"));
    }

    /// Mail can arrive while the script is busy, and go out with the turn it
    /// had already planned. The wake it asked for is then not owed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_wake_is_withdrawn_once_a_planned_turn_has_carried_the_mail() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (run, op, writer, _dev, w1, _w2) =
            setup_board(&storage, AddressedTurns::WhenIdle).await;
        let ask = async |body: &str| {
            storage
                .send_board_post(
                    NewBoardPost {
                        run_id: run,
                        journal_entry_id: None,
                        author_id: op,
                        source: source(),
                        request: BoardPostRequest {
                            request_id: Uuid::new_v4(),
                            destination: BoardDestination::Direct,
                            body: body.into(),
                            addressed: vec![BoardTarget::Question { member_id: writer }],
                            reply_to: None,
                            answers: None,
                        },
                    },
                    vec![],
                )
                .await
                .unwrap()
                .unwrap()
                .receipt
                .post
                .id
        };
        let reconsider = async || {
            storage
                .reconsider_board_wakes(Some(run), Some(w1))
                .await
                .unwrap();
            storage.list_pending_workflow_run_events(run).await.unwrap()
        };
        let first = ask("Is the last field a date?").await;
        // Still waiting, so the wake stands and is not repeated.
        assert_eq!(reconsider().await.len(), 1);
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE workflow_board_deliveries SET state='missed',missed_reason='Test'
                     WHERE post_id=?1",
                    [first.to_string()],
                )
            })
            .await
            .unwrap();
        assert!(reconsider().await.is_empty());
        assert_eq!(
            storage.list_workflow_run_events(run).await.unwrap().len(),
            1
        );
        // The next question is owed a wake of its own.
        ask("And the first?").await;
        assert_eq!(reconsider().await.len(), 1);
    }

    /// A turn can end before it carries the mail, and a script that catches
    /// the failure goes back to waiting. One more wake is owed, and no third
    /// however often the worker is looked at, until something new arrives.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_post_no_turn_carries_raises_one_more_wake_and_then_waits() {
        let storage = SqliteStorage::in_memory().unwrap();
        let (run, op, writer, _dev, w1, _w2) =
            setup_board(&storage, AddressedTurns::WhenIdle).await;
        let ask = async |body: &str| {
            storage
                .send_board_post(
                    NewBoardPost {
                        run_id: run,
                        journal_entry_id: None,
                        author_id: op,
                        source: source(),
                        request: BoardPostRequest {
                            request_id: Uuid::new_v4(),
                            destination: BoardDestination::Direct,
                            body: body.into(),
                            addressed: vec![BoardTarget::Question { member_id: writer }],
                            reply_to: None,
                            answers: None,
                        },
                    },
                    vec![],
                )
                .await
                .unwrap()
                .unwrap()
        };
        // The script takes each event it is given, and its turn then fails.
        let taken_wakes = async || {
            let mut taken = 0;
            for _ in 0..4 {
                for event in storage.list_pending_workflow_run_events(run).await.unwrap() {
                    let id = event.id.to_string();
                    storage
                        .with_conn(move |conn| {
                            conn.execute(
                                "UPDATE workflow_run_events SET delivered_at='2026-12-31T00:00:00Z'
                                 WHERE id=?1",
                                [id],
                            )
                        })
                        .await
                        .unwrap();
                    taken += 1;
                }
                storage
                    .reconsider_board_wakes(Some(run), Some(w1))
                    .await
                    .unwrap();
            }
            taken
        };
        ask("Is the last field a date?").await;
        assert_eq!(taken_wakes().await, 2);
        ask("And the first?").await;
        assert_eq!(taken_wakes().await, 2);
    }
}
