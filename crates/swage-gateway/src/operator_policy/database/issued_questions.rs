//! The private question record also supplies the card shown to the person.
//! Issue from the live gate with the protected session, owner and agent
//! binding. Persist the complete request (including the arguments shown,
//! offered scopes and deadline) before publishing its id or a display copy.
//! A failed publication can be retried from the same private record.
//!
//! Tool, location and preset questions share the private confirmation
//! transaction. On decision, load the pending issued id, check its owner,
//! current policy, timer and offered scope, then close it and derive any
//! retained answer from its issued subject and protected place in that same
//! transaction. Only the committed outcome may release the waiting operation.
//! Timeout, cancellation and repeated decisions compete for that same pending
//! row. Ordinary approval rows and their audit copies supply no decision input.

use std::io;

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use swage_protocol::client::approval::ApprovalDecision;
use swage_protocol::client::question::{
    QuestionOwner, QuestionPlace, QuestionSubject, RememberedAnswer,
};
use swage_storage::model::{
    ApprovalRequest, ApprovalState, NewApprovalRequest, Session, SessionQuestionResult,
};

use super::{
    AuthorityDatabase, bound_preset, close, decode, encode, sqlite, unbound, write_answer,
};
use uuid::Uuid;

use crate::access_gate::operator::OperatorAuthority;

/// The shared interface to the authority database's issued-question records.
/// Pending lists, individual reads and resumed cards all project these rows.
pub(crate) trait IssuedQuestions {
    fn issue(
        &self,
        session: &Session,
        place: QuestionPlace,
        request: NewApprovalRequest,
    ) -> io::Result<ApprovalRequest>;

    fn issued(&self, session: Uuid, question: Uuid) -> io::Result<Option<ApprovalRequest>>;

    fn decide(
        &self,
        operator: Option<&OperatorAuthority>,
        session: Uuid,
        question: Uuid,
        decision: &ApprovalDecision,
    ) -> io::Result<SessionQuestionResult<ApprovalRequest>>;
}

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS issued_questions (
        id TEXT PRIMARY KEY,
        session TEXT NOT NULL REFERENCES session_authority(session),
        open INTEGER NOT NULL CHECK (open IN (0, 1)),
        place TEXT NOT NULL,
        preset TEXT NOT NULL,
        record TEXT NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS issued_question_session ON issued_questions(session, open);
";

impl IssuedQuestions for AuthorityDatabase {
    fn issue(
        &self,
        session: &Session,
        place: QuestionPlace,
        request: NewApprovalRequest,
    ) -> io::Result<ApprovalRequest> {
        if place.session_id != session.id
            || place.topic_id.is_some_and(|id| id != session.topic_id)
            || request.agent_id != session.agent_id
            || matches!(request.owner, QuestionOwner::Session(_))
            || request.subject == QuestionSubject::Unrestricted
            || request.offered != request.subject.offered_scopes(&place)
        {
            return Err(unbound());
        }
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let preset = bound_preset(&transaction, session)?.ok_or_else(unbound)?;
        let question = super::issued_request(session.id, request);
        sqlite(transaction.execute(
            "INSERT INTO issued_questions(id, session, open, place, preset, record)
             VALUES (?1, ?2, 1, ?3, ?4, ?5)",
            params![
                question.id.to_string(),
                session.id.to_string(),
                encode(&place)?,
                encode(&preset)?,
                encode(&question)?
            ],
        ))?;
        sqlite(transaction.commit())?;
        Ok(question)
    }

    fn issued(&self, session: Uuid, question: Uuid) -> io::Result<Option<ApprovalRequest>> {
        Ok(self
            .issued_by_id(question)?
            .filter(|record| record.session_id == Some(session)))
    }

    fn decide(
        &self,
        operator: Option<&OperatorAuthority>,
        session: Uuid,
        question: Uuid,
        decision: &ApprovalDecision,
    ) -> io::Result<SessionQuestionResult<ApprovalRequest>> {
        if decision.is_approved() && operator.is_none() {
            return Err(unbound());
        }
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let row = sqlite(
            transaction
                .query_row(
                    "SELECT q.record, q.place, q.preset = a.preset
             FROM issued_questions q JOIN session_authority a USING (session)
             WHERE q.session = ?1 AND q.id = ?2 AND q.open",
                    params![session.to_string(), question.to_string()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, bool>(2)?,
                        ))
                    },
                )
                .optional(),
        )?;
        let Some((record, place, current_preset)) = row else {
            return Ok(SessionQuestionResult::Closed);
        };
        let mut record: ApprovalRequest = decode(&record)?;
        if record
            .timeout_at
            .is_some_and(|deadline| deadline <= Utc::now())
        {
            close(
                &mut record,
                ApprovalState::Expired,
                Some("approval timed out".to_owned()),
            );
            save_closed(&transaction, &record)?;
            sqlite(transaction.commit())?;
            return Ok(SessionQuestionResult::ExpiredNow);
        }
        let state = if decision.is_approved() {
            if !current_preset || !record.offered.contains(&decision.scope) {
                return Err(unbound());
            }
            if !decision.scope.is_once() {
                let answer = RememberedAnswer::given(
                    record.subject.clone(),
                    decision.scope,
                    &decode(&place)?,
                )
                .ok_or_else(unbound)?;
                write_answer(&transaction, &answer, Some(question))?;
            }
            ApprovalState::Approved
        } else {
            ApprovalState::Rejected
        };
        close(&mut record, state, decision.reason.clone());
        save_closed(&transaction, &record)?;
        sqlite(transaction.commit())?;
        Ok(SessionQuestionResult::InTime(record))
    }
}

impl AuthorityDatabase {
    pub(crate) fn issued_by_id(&self, question: Uuid) -> io::Result<Option<ApprovalRequest>> {
        issued_by_id(&*self.connection()?, question)
    }

    pub(crate) fn pending_issued(&self, session: Option<Uuid>) -> io::Result<Vec<ApprovalRequest>> {
        let connection = self.connection()?;
        let mut statement = sqlite(connection.prepare(
            "SELECT record FROM issued_questions WHERE open AND (?1 IS NULL OR session = ?1)",
        ))?;
        let rows = sqlite(
            statement.query_map([session.map(|id| id.to_string())], |row| {
                row.get::<_, String>(0)
            }),
        )?;
        rows.map(|row| decode(&sqlite(row)?)).collect()
    }

    pub(crate) fn close_issued(
        &self,
        id: Uuid,
        state: ApprovalState,
        reason: Option<&str>,
    ) -> io::Result<bool> {
        if !matches!(state, ApprovalState::Expired | ApprovalState::Rejected) {
            return Ok(false);
        }
        let mut connection = self.connection()?;
        let transaction =
            sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let Some(mut record) =
            issued_by_id(&transaction, id)?.filter(|record| record.state == ApprovalState::Pending)
        else {
            return Ok(false);
        };
        close(&mut record, state, reason.map(str::to_owned));
        save_closed(&transaction, &record)?;
        sqlite(transaction.commit())?;
        Ok(true)
    }
}

fn issued_by_id(connection: &Connection, id: Uuid) -> io::Result<Option<ApprovalRequest>> {
    let record = sqlite(
        connection
            .query_row(
                "SELECT record FROM issued_questions WHERE id = ?1",
                [id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional(),
    )?;
    record.map(|record| decode(&record)).transpose()
}

fn save_closed(connection: &Connection, record: &ApprovalRequest) -> io::Result<()> {
    sqlite(connection.execute(
        "UPDATE issued_questions SET open = 0, record = ?2 WHERE id = ?1",
        params![record.id.to_string(), encode(record)?],
    ))?;
    Ok(())
}
