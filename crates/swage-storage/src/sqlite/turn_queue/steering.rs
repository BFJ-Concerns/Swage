//! A queued message may be offered in several rounds. Receipt, recording
//! the message and removing it (and all its offers) share the write that
//! proves delivery, even if the reply was written first.

mod evidence;

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;
use swage_core::{ChatMessage, ContentPart, Role};
use swage_protocol::client::turn::MessageAttachment;
use uuid::Uuid;

use crate::request_input::{
    DelegationOffer, InputOffer, InputOrigin, InputReceipt, answered_requests,
};
use crate::sqlite::turn::LIVE_TURN_STATES;

use super::{json_write_error, parse_dt, parse_uuid};

pub(super) fn offer(tx: &Transaction<'_>, offer: &InputOffer) -> rusqlite::Result<()> {
    let InputOrigin::Person { queued_id } = &offer.origin else {
        return Ok(());
    };
    tx.execute(
        &format!("INSERT INTO steering_offers (queued_id, turn_id, round, position)
         SELECT q.id, t.id, ?3, ?4 FROM turn_queue q
         JOIN threads h ON h.id = q.thread_id AND h.session_id = q.session_id
         JOIN turns t ON t.thread_id = h.id AND t.id = json_extract(q.turn_options, '$.steer_turn_id')
         WHERE q.id = ?1 AND t.id = ?2 AND q.origin = 'user' AND q.attended AND NOT q.own_turn
           AND q.schedule_run_id IS NULL AND q.limits_handed_on_json IS NULL
           AND NOT EXISTS (SELECT 1 FROM turn_queue_channel_messages WHERE queued_id = q.id)
           AND t.state IN {LIVE_TURN_STATES}
         ON CONFLICT DO NOTHING"),
        params![queued_id.to_string(), offer.turn_id.to_string(), offer.round as i64, offer.position as i64],
    )?;
    Ok(())
}

fn read_offer(row: &rusqlite::Row<'_>, turn_id: Uuid) -> rusqlite::Result<InputOffer> {
    Ok(InputOffer {
        turn_id,
        origin: InputOrigin::Person {
            queued_id: parse_uuid(&row.get::<_, String>(0)?)?,
        },
        round: row.get::<_, u32>(1)? as usize,
        position: row.get::<_, u32>(2)? as usize,
    })
}

fn json_error(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

pub(super) fn offer_delegation(
    tx: &Transaction<'_>,
    offer: &DelegationOffer,
) -> rusqlite::Result<()> {
    let InputOrigin::Delegation { message_id } = &offer.offer.origin else {
        return Ok(());
    };
    tx.execute(
        &format!(
            "INSERT INTO delegation_offers
                (agent_message_id, turn_id, round, position, rendered_content, framed_content)
             SELECT a.id, t.id, ?3, ?4, ?5, ?6
             FROM agent_messages a
             JOIN turns t ON t.id = ?2
             WHERE a.id = ?1 AND a.kind = 'result' AND a.status = 'pending'
               AND t.state IN {LIVE_TURN_STATES}
             ON CONFLICT DO NOTHING"
        ),
        params![
            message_id.to_string(),
            offer.offer.turn_id.to_string(),
            offer.offer.round as i64,
            offer.offer.position as i64,
            &offer.rendered_content,
            &offer.framed_content,
        ],
    )?;
    Ok(())
}

pub(super) fn clear_delegation_offers(
    conn: &Connection,
    agent_message_id: Uuid,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM delegation_offers WHERE agent_message_id = ?1",
        [agent_message_id.to_string()],
    )?;
    Ok(())
}

pub(super) fn receipts(
    conn: &Connection,
    turn_ids: &[Uuid],
) -> rusqlite::Result<Vec<InputReceipt>> {
    let mut stmt = conn.prepare_cached(
        "SELECT r.message_id, r.round, r.position, r.request, r.turn_id, m.origin
         FROM steering_receipts r
         JOIN messages m ON m.id = r.message_id
         WHERE r.turn_id IN (SELECT value FROM json_each(?1))
         ORDER BY r.turn_id, r.round, json_extract(r.request, '$.Program.sequence'), r.position",
    )?;
    stmt.query_map(
        [serde_json::to_string(turn_ids).map_err(json_write_error)?],
        |row| {
            let message_id = parse_uuid(&row.get::<_, String>(0)?)?;
            let origin_str: String = row.get(5)?;
            let origin = if origin_str == "delegation" {
                InputOrigin::Delegation { message_id }
            } else {
                InputOrigin::Person {
                    queued_id: message_id,
                }
            };
            Ok(InputReceipt {
                offer: InputOffer {
                    turn_id: parse_uuid(&row.get::<_, String>(4)?)?,
                    origin,
                    round: row.get::<_, u32>(1)? as usize,
                    position: row.get::<_, u32>(2)? as usize,
                },
                request: serde_json::from_str(&row.get::<_, String>(3)?).map_err(json_error)?,
            })
        },
    )?
    .collect()
}

/// Apply the same masking as the capture even if a secret was registered
/// after the person submitted the message.
fn expected_message(conn: &Connection, queued_id: Uuid) -> rusqlite::Result<Option<ChatMessage>> {
    conn.query_row(
        "SELECT swage_mask(content), swage_mask_attachments(attachments), created_at
         FROM turn_queue WHERE id = ?1",
        [queued_id.to_string()],
        |row| {
            let attachments: Vec<MessageAttachment> =
                serde_json::from_str(&row.get::<_, String>(1)?).map_err(json_error)?;
            let mut parts = vec![ContentPart::Text { text: row.get(0)? }];
            parts.extend(attachments.into_iter().map(|attachment| match attachment {
                MessageAttachment::ImageUrl { url } => ContentPart::ImageUrl { url },
            }));
            Ok(ChatMessage::recorded_parts(
                queued_id,
                parse_dt(&row.get::<_, String>(2)?)?,
                Role::User,
                parts,
            ))
        },
    )
    .optional()
}

pub(in crate::sqlite) fn record(
    tx: &Transaction<'_>,
    turn_id: Uuid,
    report: Option<&str>,
    answered: Option<i64>,
) -> rusqlite::Result<()> {
    let id = turn_id.to_string();
    let pending = tx
        .prepare_cached(
            "SELECT o.queued_id, o.round, o.position, o.preview_count,
                json_extract(p.outcome_json, '$.outcome') IS 'responded'
         FROM steering_offers o LEFT JOIN provider_rounds p
           ON p.turn_id = o.turn_id AND p.round = o.round
         WHERE o.turn_id = ?1 ORDER BY o.round, o.position",
        )?
        .query_map([&id], |row| {
            Ok((
                read_offer(row, turn_id)?,
                row.get::<_, Option<u32>>(3)?.map(|count| count as usize),
                row.get::<_, bool>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !pending.is_empty() {
        let stored;
        let report_text = match report {
            Some(report) => report,
            None => {
                let Some(snapshot) = crate::sqlite::context_snapshot::read_snapshot(tx, &id)?
                else {
                    return Ok(());
                };
                stored = snapshot;
                &stored
            }
        };
        let snapshot: Value = serde_json::from_str(report_text).map_err(json_error)?;
        for (offer, mut count, responded) in pending {
            let queued = offer.origin.message_id().to_string();
            let Some(input) = expected_message(tx, offer.origin.message_id())? else {
                // A previous round in this same snapshot already took it.
                continue;
            };
            // Once a concrete attempt arrives it replaces the preview. Remember
            // how many copies the unwrapped request contained, never its body.
            if count.is_none()
                && let Some(preview) = snapshot["provider_visible"]["requests"]
                    .as_array()
                    .and_then(|requests| {
                        requests
                            .iter()
                            .find(|r| r["round"] == offer.round && r["attempt_id"].is_null())
                    })
                && let Some(n) = evidence::occurrences(&preview["request"], &input)
            {
                tx.execute(
                    "UPDATE steering_offers SET preview_count = ?3 WHERE queued_id = ?1 AND round = ?2",
                    params![queued, offer.round as i64, n as i64],
                )?;
                count = Some(n);
            }
            let round = offer.round as i64;
            let generic = (responded || answered == Some(round)).then_some(round);
            for answer in answered_requests(turn_id, &snapshot, generic) {
                // A capture can be missing its preview. In that case require
                // enough copies for every identical earlier message and peer.
                if count.is_none() && answer.request["provider"] != "generic" {
                    count = Some(tx.query_row(
                        "SELECT (SELECT count(*) FROM messages m WHERE m.thread_id = q.thread_id
                                   AND m.role = 'user' AND m.content = q.content AND m.attachments = q.attachments)
                              + (SELECT count(*) FROM steering_offers o JOIN turn_queue j ON o.queued_id = j.id
                                   WHERE o.turn_id = ?2 AND o.round = ?3
                                     AND j.content = q.content AND j.attachments = q.attachments)
                         FROM turn_queue q WHERE q.id = ?1",
                        params![queued, id, round], |row| row.get::<_, u32>(0),
                    )? as usize);
                }
                if let Some(receipt) = answer.receipt(&offer, |request| {
                    evidence::carries(request, &input, count.unwrap_or_default())
                }) {
                    settle(tx, &receipt)?;
                    break;
                }
            }
        }
    }
    record_delegation_offers(tx, turn_id, report, answered)
}

fn record_delegation_offers(
    tx: &Transaction<'_>,
    turn_id: Uuid,
    report: Option<&str>,
    answered: Option<i64>,
) -> rusqlite::Result<()> {
    let id = turn_id.to_string();
    let pending = tx
        .prepare_cached(
            "SELECT o.agent_message_id, o.round, o.position, o.preview_count,
                json_extract(p.outcome_json, '$.outcome') IS 'responded',
                swage_mask(o.rendered_content), swage_mask(o.framed_content), a.created_at
             FROM delegation_offers o
             JOIN agent_messages a ON a.id = o.agent_message_id AND a.status = 'pending'
             LEFT JOIN provider_rounds p ON p.turn_id = o.turn_id AND p.round = o.round
             WHERE o.turn_id = ?1
             ORDER BY o.round, o.position",
        )?
        .query_map([&id], |row| {
            let message_id = parse_uuid(&row.get::<_, String>(0)?)?;
            let offer = InputOffer {
                turn_id,
                origin: InputOrigin::Delegation { message_id },
                round: row.get::<_, u32>(1)? as usize,
                position: row.get::<_, u32>(2)? as usize,
            };
            Ok((
                offer,
                row.get::<_, Option<u32>>(3)?.map(|count| count as usize),
                row.get::<_, bool>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                parse_dt(&row.get::<_, String>(7)?)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if pending.is_empty() {
        return Ok(());
    }
    let stored;
    let report = match report {
        Some(report) => report,
        None => {
            let Some(snapshot) = crate::sqlite::context_snapshot::read_snapshot(tx, &id)? else {
                return Ok(());
            };
            stored = snapshot;
            &stored
        }
    };
    let snapshot: Value = serde_json::from_str(report).map_err(json_error)?;
    for (offer, mut count, responded, rendered, framed, created_at) in pending {
        let msg_id = offer.origin.message_id();
        let msg_id_str = msg_id.to_string();
        let still_pending: bool = tx
            .query_row(
                "SELECT status = 'pending' FROM agent_messages WHERE id = ?1",
                [&msg_id_str],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if !still_pending {
            continue;
        }
        let expected = ChatMessage::recorded_parts(
            msg_id,
            created_at,
            Role::User,
            vec![ContentPart::Text {
                text: framed.clone(),
            }],
        )
        .with_delivered(true);
        if count.is_none()
            && let Some(preview) = snapshot["provider_visible"]["requests"]
                .as_array()
                .and_then(|requests| {
                    requests
                        .iter()
                        .find(|r| r["round"] == offer.round && r["attempt_id"].is_null())
                })
            && let Some(n) = evidence::occurrences(&preview["request"], &expected)
        {
            tx.execute(
                "UPDATE delegation_offers SET preview_count = ?3 WHERE agent_message_id = ?1 AND round = ?2",
                params![msg_id_str, offer.round as i64, n as i64],
            )?;
            count = Some(n);
        }
        let round = offer.round as i64;
        let generic = (responded || answered == Some(round)).then_some(round);
        for answer in answered_requests(turn_id, &snapshot, generic) {
            let needed = count.unwrap_or(1);
            if let Some(receipt) = answer.receipt(&offer, |request| {
                evidence::carries(request, &expected, needed)
            }) {
                settle_delegation(tx, &receipt, &rendered, created_at)?;
                break;
            }
        }
    }
    Ok(())
}

fn settle_delegation(
    tx: &Transaction<'_>,
    receipt: &InputReceipt,
    rendered_content: &str,
    created_at: chrono::DateTime<Utc>,
) -> rusqlite::Result<()> {
    let offer = &receipt.offer;
    let msg_id = offer.origin.message_id().to_string();
    let turn = offer.turn_id.to_string();
    let Some((thread_id, agent_id)) = tx
        .query_row(
            "SELECT t.thread_id, t.agent_id
             FROM delegation_offers o
             JOIN turns t ON t.id = o.turn_id
             WHERE o.agent_message_id = ?1 AND o.turn_id = ?2 AND o.round = ?3 AND o.position = ?4",
            params![msg_id, turn, offer.round as i64, offer.position as i64],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(());
    };
    let claimed = tx.execute(
        "UPDATE agent_messages SET status = 'delivered', delivered_at = ?2
         WHERE id = ?1 AND status = 'pending'",
        params![msg_id, Utc::now().to_rfc3339()],
    )?;
    if claimed == 0 {
        tx.execute(
            "DELETE FROM delegation_offers WHERE agent_message_id = ?1",
            [&msg_id],
        )?;
        return Ok(());
    }
    let request = serde_json::to_string(&receipt.request).map_err(json_write_error)?;
    let position: i64 = tx.query_row(
        "SELECT COALESCE(
            (SELECT MIN(m.position) FROM messages m
             LEFT JOIN steering_receipts r ON r.message_id = m.id
             WHERE m.turn_id = ?2 AND (m.role = 'assistant' OR
                   (r.round, COALESCE(json_extract(r.request, '$.Program.sequence'), 0), r.position) >
                   (?3, COALESCE(json_extract(?4, '$.Program.sequence'), 0), ?5))),
            (SELECT MAX(position) + 1 FROM messages WHERE thread_id = ?1), 0)",
        params![
            thread_id,
            turn,
            offer.round as i64,
            request,
            offer.position as i64
        ],
        |row| row.get(0),
    )?;
    let tail = tx
        .prepare_cached(
            "SELECT id FROM messages WHERE thread_id = ?1 AND position >= ?2 ORDER BY position DESC",
        )?
        .query_map(params![thread_id, position], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for message in tail {
        tx.execute(
            "UPDATE messages SET position = position + 1 WHERE id = ?1",
            [message],
        )?;
    }
    tx.execute(
        "INSERT INTO messages (id, thread_id, turn_id, role, origin, delivered, content, position, agent_id, created_at)
         VALUES (?1, ?2, ?3, 'user', 'delegation', 1, ?4, ?5, ?6, ?7)",
        params![
            msg_id,
            thread_id,
            turn,
            rendered_content,
            position,
            agent_id,
            created_at.to_rfc3339(),
        ],
    )?;
    tx.execute(
        "INSERT INTO steering_receipts(message_id, turn_id, round, position, request)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            msg_id,
            turn,
            offer.round as i64,
            offer.position as i64,
            request
        ],
    )?;
    tx.execute(
        "DELETE FROM delegation_offers WHERE agent_message_id = ?1",
        [&msg_id],
    )?;
    Ok(())
}

pub(super) fn settle(tx: &Transaction<'_>, receipt: &InputReceipt) -> rusqlite::Result<()> {
    let offer = &receipt.offer;
    let queued = offer.origin.message_id().to_string();
    let turn = offer.turn_id.to_string();
    let Some(thread) = tx
        .query_row(
            "SELECT q.thread_id FROM steering_offers o JOIN turn_queue q ON q.id = o.queued_id
         WHERE o.queued_id = ?1 AND o.turn_id = ?2 AND o.round = ?3 AND o.position = ?4",
            params![queued, turn, offer.round as i64, offer.position as i64],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        // A repeated confirmation cannot move a receipt or create a message.
        return Ok(());
    };
    let request = serde_json::to_string(&receipt.request).map_err(json_write_error)?;
    // Move the tail from the end down to preserve the unique thread position
    // at every step. Usually the agent has yet to write its reply.
    let position: i64 = tx.query_row(
        "SELECT COALESCE(
            (SELECT MIN(m.position) FROM messages m
             LEFT JOIN steering_receipts r ON r.message_id = m.id
             WHERE m.turn_id = ?2 AND (m.role = 'assistant' OR
                   (r.round, COALESCE(json_extract(r.request, '$.Program.sequence'), 0), r.position) >
                   (?3, COALESCE(json_extract(?4, '$.Program.sequence'), 0), ?5))),
            (SELECT MAX(position) + 1 FROM messages WHERE thread_id = ?1), 0)",
        params![
            thread,
            turn,
            offer.round as i64,
            request,
            offer.position as i64
        ],
        |row| row.get(0),
    )?;
    let tail = tx.prepare_cached(
        "SELECT id FROM messages WHERE thread_id = ?1 AND position >= ?2 ORDER BY position DESC",
    )?.query_map(params![thread, position], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for message in tail {
        tx.execute(
            "UPDATE messages SET position = position + 1 WHERE id = ?1",
            [message],
        )?;
    }
    tx.execute(
        "INSERT INTO messages (id, thread_id, turn_id, role, origin, content, position, agent_id,
                               created_at, attachments, client_id)
         SELECT q.id, q.thread_id, t.id, 'user', q.origin, q.content, ?3, t.agent_id,
                q.created_at, q.attachments, q.client_id
         FROM turn_queue q JOIN turns t ON t.thread_id = q.thread_id
         WHERE q.id = ?1 AND t.id = ?2",
        params![queued, turn, position],
    )?;
    tx.execute(
        "INSERT INTO steering_receipts(message_id, turn_id, round, position, request)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            queued,
            turn,
            offer.round as i64,
            offer.position as i64,
            request
        ],
    )?;
    tx.execute("DELETE FROM turn_queue WHERE id = ?1", [queued])?;
    Ok(())
}
