//! The write boundary for a question owned directly by a session.
//!
//! Decisions settle the answer, its remembered scope and its authorised
//! change inside `while_pending`. Listings, reconnect, startup recovery
//! and the live timer use the same boundary with an empty operation. The
//! timer wakes at the stored deadline, including after recovery. Time spent
//! waiting for a person or a session transition belongs outside the lock.

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use crate::model::SessionQuestionResult;

/// Both timeout policies close a session question as expired. Reject
/// withholds the requested action. Interrupt ends the request there too:
/// its owner has no turn to interrupt. The state trigger audits the change.
/// What follows from it running out, a change put back, is due from then on.
pub(super) fn while_pending<T>(
    conn: &Connection,
    session_id: Uuid,
    question_id: Uuid,
    apply: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<SessionQuestionResult<T>> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let id = question_id.to_string();
    let deadline: Option<Option<String>> = tx
        .query_row(
            "SELECT timeout_at FROM approval_requests
             WHERE id = ?1 AND owner_session_id = ?2 AND state = 'pending'",
            params![id, session_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(deadline) = deadline else {
        return Ok(SessionQuestionResult::Closed);
    };
    let now = Utc::now();
    let result = if deadline
        .as_deref()
        .map(super::approval::parse_dt)
        .transpose()?
        .is_some_and(|deadline| deadline <= now)
    {
        tx.execute(
            "UPDATE approval_requests SET state = 'expired',
             decision_reason = 'question timed out', decided_at = ?2, follow_up_due = 1
             WHERE id = ?1",
            params![id, now.to_rfc3339()],
        )?;
        super::approval::sync_tool_call_status(&tx, question_id, "expired")?;
        SessionQuestionResult::ExpiredNow
    } else {
        SessionQuestionResult::InTime(apply(&tx)?)
    };
    tx.commit()?;
    Ok(result)
}
