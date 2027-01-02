//! Posts on their way to a worker's model. An offer names the request a
//! waiting post was put into, or went with because the worker had read it for
//! itself, or the turn whose task it came with. The post
//! stays waiting until such a request is known to have been answered, or a
//! program that runs its own requests says that it took the post. Whichever
//! proof comes first settles the delivery, and fixes the place in the turn of
//! a post that joined it under way. An offer that outlives its turn says that
//! the worker may have had the post.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use uuid::Uuid;

use super::{WORKER_CALL, uuid};
use crate::BoardOffer;
use crate::request_input::{AnsweredRequest, InputOffer, InputOrigin, InputReceipt, ReceivedBy};
use crate::sqlite::turn::LIVE_TURN_STATES;

/// Asked before every request of a worker's turn, and several times a second
/// while an installed program runs one.
pub(in crate::sqlite) fn mail(
    conn: &Connection,
    session_id: Uuid,
) -> rusqlite::Result<Option<(Uuid, Uuid)>> {
    conn.prepare_cached(&format!(
        "SELECT m.run_id,m.id {WORKER_CALL} AND s.id=?1
         AND EXISTS(SELECT 1 FROM workflow_board_deliveries d
             WHERE d.run_id=m.run_id AND d.member_id=m.id AND d.state='waiting')"
    ))?
    .query_row([session_id.to_string()], |row| {
        Ok((uuid(row.get(0)?)?, uuid(row.get(1)?)?))
    })
    .optional()
}

pub(in crate::sqlite) fn offer(
    tx: &Transaction<'_>,
    offers: &[BoardOffer],
) -> rusqlite::Result<()> {
    for BoardOffer { offer, shown_body } in offers {
        let InputOrigin::Board {
            run_id,
            post_id,
            member_id,
            ..
        } = &offer.origin
        else {
            continue;
        };
        tx.prepare_cached(&format!(
            "INSERT INTO workflow_board_offers
                (run_id,post_id,member_id,turn_id,round,position,shown_body)
             SELECT d.run_id,d.post_id,d.member_id,t.id,?5,?6,?7
             FROM workflow_board_deliveries d, turns t
             WHERE d.run_id=?1 AND d.post_id=?2 AND d.member_id=?3 AND d.state='waiting'
               AND t.id=?4 AND t.state IN {LIVE_TURN_STATES}
             ON CONFLICT DO NOTHING"
        ))?
        .execute(params![
            run_id.to_string(),
            post_id.to_string(),
            member_id.to_string(),
            offer.turn_id.to_string(),
            offer.round as i64,
            offer.position as i64,
            shown_body
        ])?;
    }
    Ok(())
}

/// Keep what became of the requests a turn's offers went into. A provider
/// that reports no attempts leaves its offers' outcome unknown.
pub(super) fn note_outcomes(
    conn: &Connection,
    turn: &str,
    report: &serde_json::Value,
) -> rusqlite::Result<()> {
    for attempt in report["provider_attempts"].as_array().into_iter().flatten() {
        let outcome = match attempt["outcome"].as_str() {
            Some("outstanding") => "unknown",
            Some("not_sent") => "refused",
            Some("failed") if attempt["contributed_output"] != true => "refused",
            _ => "maybe_read",
        };
        // What a turn opened with, as round 0, is in every request of it.
        conn.prepare_cached(
            "UPDATE workflow_board_offers SET outcome=?3
             WHERE turn_id=?1 AND round IN (0,?2) AND outcome<>'maybe_read'",
        )?
        .execute(params![turn, attempt["round"].as_i64(), outcome])?;
    }
    Ok(())
}

pub(super) struct Joined {
    pub round: i64,
    pub position: i64,
    pub request: String,
}

/// Where a delivery joined the turn, unless it came with the turn's task.
pub(super) fn place(
    conn: &Connection,
    run: &str,
    post: &str,
    member: &str,
    turn: &str,
    answer: &AnsweredRequest<'_>,
) -> rusqlite::Result<Option<Joined>> {
    let Some(request) = answer.received_by() else {
        return Ok(None);
    };
    let request = serde_json::to_string(&request).map_err(json_error)?;
    conn.query_row(
        "SELECT round,position FROM workflow_board_offers
         WHERE run_id=?1 AND post_id=?2 AND member_id=?3 AND turn_id=?4 AND round=?5",
        params![run, post, member, turn, answer.round() as i64],
        |row| {
            Ok(Joined {
                round: row.get(0)?,
                position: row.get(1)?,
                request,
            })
        },
    )
    .optional()
}

pub(super) fn forget(
    conn: &Connection,
    run: &str,
    post: &str,
    member: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM workflow_board_offers WHERE run_id=?1 AND post_id=?2 AND member_id=?3",
        params![run, post, member],
    )?;
    Ok(())
}

/// A program says that it took an offered post. A second confirmation, or
/// one of a post the worker has since read, changes nothing.
pub(in crate::sqlite) fn confirm(
    tx: &Transaction<'_>,
    receipt: &InputReceipt,
) -> rusqlite::Result<()> {
    let InputOrigin::Board {
        run_id,
        post_id,
        member_id,
        ..
    } = &receipt.offer.origin
    else {
        return Ok(());
    };
    let (run, post, member) = (
        run_id.to_string(),
        post_id.to_string(),
        member_id.to_string(),
    );
    let unconfirmed = match &receipt.request {
        ReceivedBy::SentToProgram { program, .. } => Some(program.as_str()),
        _ => None,
    };
    let request = serde_json::to_string(&receipt.request).map_err(json_error)?;
    let settled = tx.execute(
        "UPDATE workflow_board_deliveries AS d SET state='sent',turn_id=o.turn_id,
            notice_only=NOT (o.shown_body=swage_mask(p.body)),carried_turn_id=o.turn_id,
            carried_body=o.shown_body,carried_whole=(o.shown_body=swage_mask(p.body)),
            joined_round=o.round,joined_position=o.position,joined_request=?7,unconfirmed_by=?8,
            carried_unconfirmed=(?8 IS NOT NULL)
         FROM workflow_board_offers o JOIN workflow_board_posts p
           ON p.run_id=o.run_id AND p.id=o.post_id
         WHERE o.run_id=?1 AND o.post_id=?2 AND o.member_id=?3 AND o.turn_id=?4
           AND o.round=?5 AND o.position=?6
           AND d.run_id=o.run_id AND d.post_id=o.post_id AND d.member_id=o.member_id
           AND d.state='waiting'",
        params![
            run,
            post,
            member,
            receipt.offer.turn_id.to_string(),
            receipt.offer.round as i64,
            receipt.offer.position as i64,
            request,
            unconfirmed
        ],
    )?;
    if settled > 0 {
        forget(tx, &run, &post, &member)?;
    }
    Ok(())
}

pub(in crate::sqlite) fn receipts(
    conn: &Connection,
    turn_ids: &[Uuid],
) -> rusqlite::Result<Vec<InputReceipt>> {
    conn.prepare_cached(
        "SELECT d.run_id,d.post_id,d.member_id,p.author_id,p.source_json,
                d.carried_turn_id,d.joined_round,d.joined_position,d.joined_request
         FROM workflow_board_deliveries d
         JOIN workflow_board_posts p ON p.run_id=d.run_id AND p.id=d.post_id
         WHERE d.joined_round IS NOT NULL
           AND d.carried_turn_id IN (SELECT value FROM json_each(?1))
         ORDER BY d.carried_turn_id,d.joined_round,
            json_extract(d.joined_request,'$.Program.sequence'),d.joined_position",
    )?
    .query_map(
        [serde_json::to_string(turn_ids).map_err(json_error)?],
        |row| {
            Ok(InputReceipt {
                offer: InputOffer {
                    turn_id: uuid(row.get(5)?)?,
                    round: row.get::<_, u32>(6)? as usize,
                    position: row.get::<_, u32>(7)? as usize,
                    origin: InputOrigin::Board {
                        run_id: uuid(row.get(0)?)?,
                        post_id: uuid(row.get(1)?)?,
                        member_id: uuid(row.get(2)?)?,
                        author_id: uuid(row.get(3)?)?,
                        source: serde_json::from_str(&row.get::<_, String>(4)?)
                            .map_err(json_error)?,
                    },
                },
                request: serde_json::from_str::<ReceivedBy>(&row.get::<_, String>(8)?)
                    .map_err(json_error)?,
            })
        },
    )?
    .collect()
}

fn json_error(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}
