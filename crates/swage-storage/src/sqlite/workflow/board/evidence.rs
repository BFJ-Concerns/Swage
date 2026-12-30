//! Keep proof of a delivery with the request that carried it. A provider
//! preview alone is insufficient. An adapter can refuse the request or a
//! wrapper can remove the material before the call leaves.
use super::WORKER_CALL;
use rusqlite::{Connection, params};
use serde_json::Value;

use swage_core::board_post::{heading, marked_body};

struct Post<'a> {
    run: &'a str,
    discussion: &'a str,
    id: &'a str,
    seq: u64,
    body: &'a str,
}

impl Post<'_> {
    // workflow_inspect returns one post, or a page from one discussion.
    // A listing, a reply_to or a read whose result never went out is no proof.
    fn read_whole(&self, result: &Value) -> bool {
        let matches = |post: &Value| post["post_id"] == self.id && post["body"] == self.body;
        result["run_id"] == self.run
            && result["discussion_id"] == self.discussion
            && (matches(&result["post"])
                || result["posts"]
                    .as_array()
                    .is_some_and(|posts| posts.iter().any(matches)))
    }

    fn evidence(&self, value: &Value) -> Option<bool> {
        match value {
            Value::String(text)
                if text.contains(self.id)
                    && text.contains(self.run)
                    && text.contains(self.discussion) =>
            {
                if text.contains(&heading(self.id, self.seq)) {
                    return Some(text.contains(&marked_body(self.id, self.body)));
                }
                // Providers usually carry a tool result as JSON text.
                serde_json::from_str(text)
                    .ok()
                    .filter(|v| self.read_whole(v))
                    .map(|_| true)
            }
            Value::Array(items) => items.iter().filter_map(|v| self.evidence(v)).max(),
            Value::Object(_) if self.read_whole(value) => Some(true),
            Value::Object(obj) => obj.values().filter_map(|v| self.evidence(v)).max(),
            _ => None,
        }
    }
}

pub(in crate::sqlite) fn record_deliveries(
    conn: &Connection,
    turn: &str,
    report: Option<&str>,
    answered: Option<i64>,
) -> rusqlite::Result<()> {
    let mut query = conn.prepare_cached(&format!(
        "WITH recipient AS (SELECT m.run_id,m.id {WORKER_CALL}
            AND s.id=(SELECT th.session_id FROM turns t JOIN threads th ON th.id=t.thread_id WHERE t.id=?1))
         SELECT d.run_id,d.member_id,d.post_id,p.discussion_id,p.body,p.seq
         FROM recipient m JOIN workflow_board_deliveries d ON d.run_id=m.run_id AND d.member_id=m.id
         JOIN workflow_board_posts p ON p.run_id=d.run_id AND p.id=d.post_id
         WHERE (d.state='waiting' OR d.notice_only=1) AND d.reason='following'"))?;
    let pending = query
        .query_map([turn], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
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
    let mut requests: Vec<_> = snapshot["provider_attempts"]
        .as_array()
        .into_iter()
        .flatten()
        // An installed program can still refuse an outstanding prompt
        // at sign-in. A transport can likewise fail before dispatch.
        // Count an unsuccessful attempt only if it actually contributed
        // output, as the turn's serving-model record does.
        .filter(|a| match a["outcome"].as_str() {
            Some("succeeded") => true,
            Some("failed" | "interrupted") => a["contributed_output"] == true,
            _ => false,
        })
        .filter_map(|a| a.get("request"))
        .collect();
    // A generic provider can implement stream() without transport-level
    // attempts. Only a response to this exact round confirms its request.
    if let Some(round) = answered
        && snapshot["provider_attempts"]
            .as_array()
            .is_none_or(|attempts| !attempts.iter().any(|a| a["round"] == round))
    {
        requests.extend(
            snapshot["provider_visible"]["requests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["round"] == round && r["request"]["provider"] == "generic")
                .map(|r| &r["request"]),
        );
    }
    for (run, member, id, discussion, body, seq) in pending {
        let post = Post {
            run: &run,
            discussion: &discussion,
            id: &id,
            seq,
            body: &body,
        };
        if let Some(whole) = requests.iter().filter_map(|v| post.evidence(v)).max() {
            conn.execute(
                "UPDATE workflow_board_deliveries SET state='sent',turn_id=?4,notice_only=?5
                WHERE run_id=?1 AND member_id=?2 AND post_id=?3
                  AND (state='waiting' OR (notice_only=1 AND NOT ?5))",
                params![run, member, id, turn, !whole],
            )?;
        }
    }
    Ok(())
}
