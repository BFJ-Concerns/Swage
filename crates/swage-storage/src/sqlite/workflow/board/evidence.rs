//! Keep proof of a delivery with the request that carried it. A provider
//! preview alone is insufficient. An adapter can refuse the request or a
//! wrapper can remove the material before the call leaves.
//!
//! A post reached a worker's model when a request that was answered carried
//! it. A request that broke off was answered where the turn kept something
//! the model said or did in that same round: reasoning alone is no answer,
//! and nor is what an earlier round of the turn produced.
//! [`crate::board_evidence`] says what it is for a request to carry a post.
use super::{WORKER_CALL, arrival};
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::board_evidence::Post;
use crate::request_input::{AnsweredRequest, answered_requests};

/// Whether the turn still has what a broken-off request produced. Its calls
/// are kept by round. Its words are the turn's last, so any reply is theirs.
fn kept_its_output(
    conn: &Connection,
    turn: &str,
    answer: &AnsweredRequest<'_>,
) -> rusqlite::Result<bool> {
    if !answer.broke_off() {
        return Ok(true);
    }
    if !answer.contributed_reply() {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE turn_id=?1 AND role='assistant')
             OR EXISTS(SELECT 1 FROM tool_calls WHERE turn_id=?1 AND provider_round=?2)",
        params![turn, answer.round() as i64],
        |row| row.get(0),
    )
}

pub(in crate::sqlite) fn record_deliveries(
    conn: &Connection,
    turn_id: uuid::Uuid,
    report: Option<&str>,
    answered: Option<i64>,
) -> rusqlite::Result<()> {
    let id = turn_id.to_string();
    let turn = id.as_str();
    let mut query = conn.prepare_cached(&format!(
        "WITH recipient AS (SELECT m.run_id,m.id {WORKER_CALL}
            AND s.id=(SELECT th.session_id FROM turns t JOIN threads th ON th.id=t.thread_id WHERE t.id=?1))
         SELECT d.run_id,d.member_id,d.post_id,p.discussion_id,swage_mask(p.body),p.seq
         FROM recipient m JOIN workflow_board_deliveries d ON d.run_id=m.run_id AND d.member_id=m.id
         JOIN workflow_board_posts p ON p.run_id=d.run_id AND p.id=d.post_id
         WHERE (d.state='waiting' OR d.notice_only=1)
           AND d.reason IN ('following', 'mention', 'direct', 'question')"
    ))?;
    let pending = query
        .query_map([turn], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)? as u64,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if pending.is_empty() {
        return Ok(());
    }
    let stored;
    let text = match report {
        Some(report) => report,
        None => {
            let Some(snapshot) = crate::sqlite::context_snapshot::read_snapshot(conn, turn)? else {
                return Ok(());
            };
            stored = snapshot;
            &stored
        }
    };
    let snapshot: Value = serde_json::from_str(text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let mut requests = Vec::new();
    for answer in answered_requests(turn_id, &snapshot, answered) {
        if kept_its_output(conn, turn, &answer)? {
            requests.push(answer);
        }
    }
    requests.sort_by_key(AnsweredRequest::round);
    for (run, member, id, discussion, body, seq) in pending {
        let post = Post {
            run: &run,
            discussion: discussion.as_deref(),
            id: &id,
            seq,
            body: &body,
        };
        let mut whole = false;
        // Later requests carry the same delivery again, as history.
        let mut delivered = None;
        for answer in &requests {
            let carried = post.carried(answer.request);
            whole |= carried.whole;
            if let (None, Some(shown)) = (&delivered, carried.delivered) {
                delivered = Some((shown, answer));
            }
        }
        if !whole && delivered.is_none() {
            continue;
        }
        let joined = match &delivered {
            Some((_, answer)) => arrival::place(conn, &run, &id, &member, turn, answer)?,
            None => None,
        };
        let shown = delivered.map(|(shown, _)| shown);
        conn.execute(
            "UPDATE workflow_board_deliveries SET state='sent',turn_id=?4,notice_only=?5,
             carried_turn_id=CASE WHEN state='waiting' AND ?6 IS NOT NULL THEN ?4 ELSE carried_turn_id END,
             carried_body=CASE WHEN state='waiting' THEN ?6 ELSE carried_body END,
             carried_whole=CASE WHEN state='waiting' THEN ?7 ELSE carried_whole END,
             joined_round=CASE WHEN state='waiting' THEN ?8 ELSE joined_round END,
             joined_position=CASE WHEN state='waiting' THEN ?9 ELSE joined_position END,
             joined_request=CASE WHEN state='waiting' THEN ?10 ELSE joined_request END
            WHERE run_id=?1 AND member_id=?2 AND post_id=?3
              AND (state='waiting' OR (notice_only=1 AND NOT ?5))",
            params![
                run,
                member,
                id,
                turn,
                !whole,
                shown,
                shown.map(|shown| shown == body),
                joined.as_ref().map(|j| j.round),
                joined.as_ref().map(|j| j.position),
                joined.as_ref().map(|j| &j.request),
            ],
        )?;
        arrival::forget(conn, &run, &id, &member)?;
    }
    Ok(())
}
