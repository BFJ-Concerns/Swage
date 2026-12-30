//! Keep proof of a delivery with the request that carried it. A provider
//! preview alone is insufficient. An adapter can refuse the request or a
//! wrapper can remove the material before the call leaves.
//!
//! One rule decides whether a post reached a worker's model:
//! - The attempt must have completed (`succeeded`), or failed/interrupted
//!   after producing surviving turn output (an assistant message or a tool
//!   call, never reasoning alone).
//! - Inside a confirmed attempt's request, a structured `workflow_inspect`
//!   result (object or JSON string) is matched solely by its structured post
//!   fields, never as delivery prose; delivery prose is split at top-level
//!   `<post id>` boundaries so quoted headings or marks inside another post's
//!   body cannot forge delivery of an unrelated post.
use super::WORKER_CALL;
use rusqlite::{Connection, params};
use serde_json::Value;

use swage_core::board_post::{heading, scan_delivery};

#[derive(Default)]
struct Receipt<'a> {
    whole: bool,
    // None for a tool read alone; Some("") for a withheld notice; Some(slice)
    // for the exact beginning shown in the task delivery block.
    prefix_body: Option<&'a str>,
}

struct Post<'a> {
    run: &'a str,
    discussion: Option<&'a str>,
    id: &'a str,
    seq: u64,
    body: &'a str,
}

impl Post<'_> {
    // workflow_inspect returns one post, a page from one discussion, or an
    // inbox / direct view. A listing, a reply_to or a read whose result never
    // went out is no proof.
    fn read_whole(&self, result: &Value) -> bool {
        if result["run_id"] != self.run {
            return false;
        }
        let matches = |post: &Value| post["post_id"] == self.id && post["body"] == self.body;
        match self.discussion {
            Some(discussion) => {
                if result["discussion_id"] == discussion
                    && (matches(&result["post"])
                        || result["posts"]
                            .as_array()
                            .is_some_and(|posts| posts.iter().any(matches)))
                {
                    return true;
                }
                // An inbox/question read can also carry the full post directly.
                result["items"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item["discussion_id"] == discussion && matches(item))
                })
            }
            None => {
                result["discussion_id"].is_null()
                    && (matches(&result["post"])
                        || result["posts"]
                            .as_array()
                            .is_some_and(|posts| posts.iter().any(matches))
                        || result["items"]
                            .as_array()
                            .is_some_and(|items| items.iter().any(matches)))
            }
        }
    }

    fn evidence<'a>(&self, value: &'a Value, receipt: &mut Receipt<'a>) {
        match value {
            Value::String(text)
                if text.contains(self.id)
                    && text.contains(self.run)
                    && self
                        .discussion
                        .is_none_or(|discussion| text.contains(discussion)) =>
            {
                if text.trim_start().starts_with('{')
                    && let Ok(result @ Value::Object(_)) = serde_json::from_str::<Value>(text)
                {
                    receipt.whole |= self.read_whole(&result);
                    return;
                }
                let (frame, bodies) = scan_delivery(text);
                if frame.contains(&heading(self.id, self.seq)) {
                    let shown = bodies
                        .into_iter()
                        .find_map(|(id, body)| (id == self.id).then_some(body))
                        .filter(|shown| self.body.starts_with(shown))
                        .unwrap_or_default();
                    let replace = receipt
                        .prefix_body
                        .is_none_or(|prev| shown.len() > prev.len());
                    if replace {
                        receipt.prefix_body = Some(shown);
                    }
                    receipt.whole |= shown == self.body;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.evidence(item, receipt);
                }
            }
            Value::Object(_) if self.read_whole(value) => receipt.whole = true,
            Value::Object(obj) => {
                for item in obj.values() {
                    self.evidence(item, receipt);
                }
            }
            _ => {}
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
    // A failed or interrupted attempt counts only when the turn produced
    // surviving output (an assistant reply or a tool call), so a primary
    // model that streamed only reasoning before failing does not consume the
    // delivery ahead of a fallback.
    let turn_has_output: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE turn_id=?1 AND role='assistant')
             OR EXISTS(SELECT 1 FROM tool_calls WHERE turn_id=?1)",
        [turn],
        |row| row.get(0),
    )?;
    let mut requests: Vec<_> = snapshot["provider_attempts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| match a["outcome"].as_str() {
            Some("succeeded") => true,
            Some("failed" | "interrupted") => a["contributed_output"] == true && turn_has_output,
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
            discussion: discussion.as_deref(),
            id: &id,
            seq,
            body: &body,
        };
        let mut receipt = Receipt::default();
        for request in &requests {
            post.evidence(request, &mut receipt);
        }
        if receipt.whole || receipt.prefix_body.is_some() {
            let prefix_whole = receipt.prefix_body.map(|shown| shown == body.as_str());
            conn.execute(
                "UPDATE workflow_board_deliveries SET state='sent',turn_id=?4,notice_only=?5,
                 prefix_turn_id=CASE WHEN state='waiting' AND ?6 IS NOT NULL THEN ?4 ELSE prefix_turn_id END,
                 prefix_body=CASE WHEN state='waiting' THEN ?6 ELSE prefix_body END,
                 prefix_whole=CASE WHEN state='waiting' THEN ?7 ELSE prefix_whole END
                WHERE run_id=?1 AND member_id=?2 AND post_id=?3
                  AND (state='waiting' OR (notice_only=1 AND NOT ?5))",
                params![
                    run,
                    member,
                    id,
                    turn,
                    !receipt.whole,
                    receipt.prefix_body,
                    prefix_whole
                ],
            )?;
        }
    }
    Ok(())
}
