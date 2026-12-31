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

use crate::board_evidence::Post;
use crate::request_input::{AnsweredRequest, answered_requests};
use crate::sqlite::context_snapshot::Requests;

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
    source: Requests<'_>,
) -> rusqlite::Result<()> {
    let id = turn_id.to_string();
    let turn = id.as_str();
    let mut query = conn.prepare_cached(&format!(
        "WITH recipient AS (SELECT m.run_id,m.id {WORKER_CALL}
            AND s.id=(SELECT th.session_id FROM turns t JOIN threads th ON th.id=t.thread_id WHERE t.id=?1))
         SELECT d.run_id,d.member_id,d.post_id,p.discussion_id,swage_mask(p.body),p.seq
         FROM recipient m JOIN workflow_board_deliveries d ON d.run_id=m.run_id AND d.member_id=m.id
         JOIN workflow_board_posts p ON p.run_id=d.run_id AND p.id=d.post_id
         WHERE (d.state='waiting' OR d.notice_only=1 OR d.unconfirmed_by IS NOT NULL)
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
    let Some(snapshot) = source.report(conn, turn)? else {
        return Ok(());
    };
    let mut requests = Vec::new();
    for answer in answered_requests(turn_id, &snapshot, source.answered()) {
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
        let mut handed_to = None;
        for answer in &requests {
            let request = answer.request;
            // No field of the adapter's local account proves what the
            // endpoint saw. Only its outgoing document can do that.
            let carried = post.carried(request.get("body").unwrap_or(request));
            if request["board_handover"]
                .as_array()
                .is_some_and(|posts| posts.iter().any(|post| post == &id))
                && let Some(provider) = request["provider"].as_str()
            {
                handed_to.get_or_insert((provider, answer));
            }
            whole |= carried.whole;
            if let (None, Some(shown)) = (&delivered, carried.delivered) {
                delivered = Some((shown, answer));
            }
        }
        // An answered, opaque translation establishes only that the
        // adapter took the post. Keep its place in the transcript without
        // advertising it as delivered or announcing it again. A later
        // evidenced request (including a manual read) can still settle it.
        let (via, request) = if let Some((_, answer)) = delivered {
            (None, Some(answer))
        } else if whole {
            (None, None)
        } else if let Some((provider, answer)) = handed_to {
            (Some(provider), Some(answer))
        } else {
            continue;
        };
        let joined = match request {
            Some(answer) => arrival::place(conn, &run, &id, &member, turn, answer)?,
            None => None,
        };
        let shown = delivered
            .map(|(shown, _)| shown)
            .or_else(|| joined.as_ref().map(|j| j.shown_body.as_str()));
        conn.execute(
            "UPDATE workflow_board_deliveries SET state='sent',turn_id=?4,notice_only=?5,unconfirmed_by=?11,
             carried_turn_id=CASE WHEN carried_turn_id IS NULL AND ?6 IS NOT NULL THEN ?4 ELSE carried_turn_id END,
             carried_body=CASE WHEN carried_turn_id IS NULL THEN ?6 ELSE carried_body END,
             carried_whole=CASE WHEN carried_turn_id IS NULL THEN ?7 ELSE carried_whole END,
             joined_round=CASE WHEN carried_turn_id IS NULL THEN ?8 ELSE joined_round END,
             joined_position=CASE WHEN carried_turn_id IS NULL THEN ?9 ELSE joined_position END,
             joined_request=CASE WHEN carried_turn_id IS NULL THEN ?10 ELSE joined_request END
            WHERE run_id=?1 AND member_id=?2 AND post_id=?3
              AND (state='waiting' OR (?11 IS NULL AND ((notice_only=1 AND NOT ?5) OR unconfirmed_by IS NOT NULL)))",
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
                via,
            ],
        )?;
        arrival::forget(conn, &run, &id, &member)?;
    }
    Ok(())
}
