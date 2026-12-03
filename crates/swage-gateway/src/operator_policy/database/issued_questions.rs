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

use swage_protocol::client::approval::ApprovalDecision;
use swage_storage::model::{ApprovalRequest, NewApprovalRequest, Session, SessionQuestionResult};
use uuid::Uuid;

use crate::access_gate::operator::OperatorAuthority;

/// The shared interface to the authority database's issued-question records.
/// Pending lists, individual reads and resumed cards all project these rows.
pub(crate) trait IssuedQuestions {
    fn issue(&self, session: &Session, request: NewApprovalRequest) -> io::Result<ApprovalRequest>;

    fn issued(&self, session: Uuid, question: Uuid) -> io::Result<Option<ApprovalRequest>>;

    fn decide(
        &self,
        operator: &OperatorAuthority,
        session: Uuid,
        question: Uuid,
        decision: &ApprovalDecision,
    ) -> io::Result<SessionQuestionResult<ApprovalRequest>>;
}
