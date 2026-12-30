//! Keep board writes under one run's transaction. For a send, look up
//! (run, author, request_id) before reading today's followers. Compare
//! the intent on a retry, then return the existing post. Only a fresh
//! send checks liveness, resolves targets and writes the post, deliveries
//! and work due together. Never wait for a worker inside the transaction.

use rusqlite::{Connection, OptionalExtension, params};
use swage_protocol::client::workflow::board::{
    AddressedTurns, BoardDirectory, BoardMember, BoardRole,
};
use uuid::Uuid;

use super::{JOURNAL_COLUMNS, complete_entry, journal_row, uuid};
use crate::{BoardPublication, WorkflowJournalRecord};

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
    let mut query = conn.prepare(
        "SELECT id, address, responsibility, role, worker_id FROM workflow_board_members
         WHERE run_id = ?1 ORDER BY address",
    )?;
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
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(BoardDirectory {
        run_id,
        addressed_turns,
        members,
    }))
}

use super::{NEVER_GOES_ON, time};
use crate::{BoardRefusal, BoardResult, NewBoardPost};
use chrono::Utc;
use sha2::{Digest, Sha512};
use swage_protocol::client::workflow::{
    WorkflowRunEventSource,
    board::{
        BoardDelivery, BoardDeliveryReason, BoardDeliveryState, BoardDestination,
        BoardFollowRequest, BoardFollower, BoardPost, BoardPostRequest, BoardReceipt, BoardTarget,
        WorkflowBoard,
    },
};

fn ended(conn: &Connection, run: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!("SELECT {NEVER_GOES_ON} FROM workflow_runs r WHERE id=?1"),
        [run],
        |row| row.get(0),
    )
}

const POST_COLUMNS: &str =
    "run_id,id,seq,author_id,source_json,request_id,discussion_id,reply_to_id,title,body,posted_at";

fn read_post(row: &rusqlite::Row<'_>) -> rusqlite::Result<BoardPost> {
    let destination = match row.get(8)? {
        Some(title) => BoardDestination::Open { title },
        None => BoardDestination::Discussion {
            discussion_id: uuid(row.get(6)?)?,
        },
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

fn read_board(conn: &Connection, run_id: Uuid) -> rusqlite::Result<WorkflowBoard> {
    let run = run_id.to_string();
    let directory = directory(conn, run_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let ended = ended(conn, &run)?;
    let posts = conn
        .prepare(&format!(
            "SELECT {POST_COLUMNS} FROM workflow_board_posts
        WHERE run_id=?1 AND discussion_id IS NOT NULL ORDER BY seq"
        ))?
        .query_map([&run], read_post)?
        .collect::<rusqlite::Result<_>>()?;
    // The same permanent closing facts also decide which sends are still
    // possible. Parking or interrupting a resumable run leaves mail waiting.
    let sql = format!(
        "SELECT d.post_id, d.member_id, d.state, d.inbox_at, d.turn_id,
                d.notice_only, d.missed_reason, {WORKER_CLOSED_BY}
         FROM workflow_board_deliveries d
         JOIN workflow_board_members m ON m.run_id=d.run_id AND m.id=d.member_id
         JOIN workflow_board_posts p ON p.run_id=d.run_id AND p.id=d.post_id
         WHERE d.run_id=?1 AND p.discussion_id IS NOT NULL ORDER BY p.seq, m.address"
    );
    let deliveries = conn
        .prepare(&sql)?
        .query_map([&run], |row| {
            let delivery = match row.get::<_, String>(2)?.as_str() {
                "inbox" => BoardDeliveryState::Inbox {
                    at: time(row.get(3)?)?,
                },
                "sent" => BoardDeliveryState::Sent {
                    turn_id: uuid(row.get(4)?)?,
                    notice_only: row.get(5)?,
                },
                "missed" => BoardDeliveryState::Missed {
                    reason: row.get(6)?,
                },
                "waiting" if row.get::<_, Option<String>>(7)?.as_deref() == Some("script") => {
                    BoardDeliveryState::Missed {
                        reason: "The worker closed before receiving this post.".into(),
                    }
                }
                "waiting" if ended || row.get::<_, Option<String>>(7)?.is_some() => {
                    BoardDeliveryState::Missed {
                        reason: "The run ended before this post reached the worker.".into(),
                    }
                }
                "waiting" => BoardDeliveryState::Waiting,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(BoardDelivery {
                run_id,
                post_id: uuid(row.get(0)?)?,
                member_id: uuid(row.get(1)?)?,
                reason: BoardDeliveryReason::Following,
                delivery,
                answer_post_id: None,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(WorkflowBoard {
        directory,
        ended,
        posts,
        followers: followers(conn, &run, None)?,
        deliveries,
    })
}

pub(super) fn snapshot(conn: &Connection, run_id: Uuid) -> rusqlite::Result<WorkflowBoard> {
    let tx = conn.unchecked_transaction()?;
    let board = read_board(&tx, run_id)?;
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
    let board = read_board(&tx, run_id)?;
    tx.commit()?;
    Ok(Ok(board))
}

fn unsupported(request: &BoardPostRequest) -> Option<&'static str> {
    if matches!(request.destination, BoardDestination::Direct) {
        return Some("Direct messages");
    }
    if request.answers.is_some() {
        return Some("Answers to questions");
    }
    request.addressed.first().map(|target| match target {
        BoardTarget::Mention { .. } => "Mentions",
        BoardTarget::Question { .. } => "Questions",
        BoardTarget::Specialist { .. } => "Specialist requests",
    })
}

fn receipt(
    conn: &Connection,
    post: BoardPost,
    already_sent: bool,
) -> rusqlite::Result<BoardReceipt> {
    let discussion = match post.post.destination {
        BoardDestination::Open { .. } => post.id,
        BoardDestination::Discussion { discussion_id } => discussion_id,
        BoardDestination::Direct => return Err(rusqlite::Error::InvalidQuery),
    };
    let run = post.run_id.to_string();
    let goes_to = conn
        .prepare(
            "SELECT m.address FROM workflow_board_deliveries d
        JOIN workflow_board_members m ON m.run_id=d.run_id AND m.id=d.member_id
        WHERE d.run_id=?1 AND d.post_id=?2 ORDER BY m.address",
        )?
        .query_map(params![run, post.id.to_string()], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let following = followers(conn, &run, Some(&discussion.to_string()))?
        .iter()
        .any(|s| s.member_id == post.author_id);
    Ok(BoardReceipt {
        post,
        already_sent,
        goes_to,
        following,
    })
}

pub(super) fn send(
    conn: &Connection,
    post: NewBoardPost,
    enrol: Vec<String>,
) -> rusqlite::Result<BoardResult<BoardPublication>> {
    let request = &post.request;
    if let Some(kind) = unsupported(request) {
        return Ok(Err(BoardRefusal::Unsupported(kind)));
    }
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
                "SELECT {POST_COLUMNS},intent_hash FROM workflow_board_posts
        WHERE run_id=?1 AND author_id=?2 AND request_id=?3"
            ),
            params![run, author, key],
            |r| Ok((read_post(r)?, r.get::<_, Vec<u8>>(11)?)),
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
        }));
    }
    if ended(&tx, &run)? {
        return Ok(Err(BoardRefusal::Closed));
    }
    if !available(&tx, &run, &author)? {
        return Ok(Err(BoardRefusal::Missing));
    }
    let id = Uuid::new_v4().to_string();
    let (discussion, title) = match &request.destination {
        BoardDestination::Open { title } if request.reply_to.is_none() => (id.clone(), Some(title)),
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
            (root, None)
        }
        _ => return Ok(Err(BoardRefusal::Missing)),
    };
    let source = serde_json::json!(post.source).to_string();
    let now = Utc::now().to_rfc3339();
    tx.execute("INSERT INTO workflow_board_posts(run_id,id,seq,author_id,source_json,request_id,discussion_id,reply_to_id,title,body,posted_at,intent_hash)
        VALUES(?1,?2,(SELECT COALESCE(MAX(seq),0)+1 FROM workflow_board_posts WHERE run_id=?1),?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![run,id,author,source,key,discussion,request.reply_to.map(|p|p.to_string()),title,request.body,now,&fingerprint[..]])?;
    if title.is_some() {
        subscribe(&tx, &run, &discussion, &author, true, &source)?;
        let mut seen = std::collections::HashSet::new();
        for (index, address) in enrol.into_iter().enumerate() {
            let member: Option<String> = tx
                .query_row(
                    "SELECT id FROM workflow_board_members
                 WHERE run_id=?1 AND address=?2 AND role IN ('operator','worker')",
                    params![run, address],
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
                subscribe(&tx, &run, &discussion, &member, true, &source)?;
            }
        }
    }
    // The script authors openings but has no inbox or turns.
    for follower in followers(&tx, &run, Some(&discussion))? {
        if follower.member_id == post.author_id {
            continue;
        }
        tx.execute("INSERT INTO workflow_board_deliveries(run_id,post_id,member_id,reason,state,inbox_at)
            SELECT run_id,?2,id,'following',CASE role WHEN 'operator' THEN 'inbox' ELSE 'waiting' END,
                   CASE role WHEN 'operator' THEN ?4 END
            FROM workflow_board_members WHERE run_id=?1 AND id=?3 AND role IN ('operator','worker')",
            params![run,id,follower.member_id.to_string(),now])?;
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
    Ok(Ok(BoardPublication { receipt, journal }))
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

mod evidence;
pub(in crate::sqlite) use evidence::record_deliveries;
