//! Where an arrival reached the model, or was handed to a program that
//! cannot confirm which request read it.
//!
//! Keep the offer with its source row until there is evidence for that
//! particular item in that request. Commit the first receipt with the
//! source's change of state. Repeated snapshots, retries and later requests
//! carrying the same history must leave that place alone. Without a receipt
//! the item remains pending, including when the turn ends.
//!
//! Replay in (round, position) order, after all earlier rounds' results and
//! before this round's reply and calls. Keep the receipt even if there is
//! no reply row, as when Stop interrupts the stream. Read the admitted
//! material from its source record, never from an edited provider capture.
//! Within a hosted round use the program's request sequence before position
//! and interleave with complete calls at the recorded call boundary.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use swage_protocol::client::workflow::WorkflowRunEventSource;
use uuid::Uuid;

/// The durable identity and authorship of one arrival. A post by the person
/// is still board material. The member who wrote it and whoever acted for
/// them come from the post, independently of the member receiving it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum InputOrigin {
    Person {
        queued_id: Uuid,
    },
    Board {
        run_id: Uuid,
        post_id: Uuid,
        member_id: Uuid,
        author_id: Uuid,
        source: WorkflowRunEventSource,
    },
    /// A detached helper's completed Result arriving during a running turn.
    Delegation {
        message_id: Uuid,
    },
}

impl InputOrigin {
    /// Stable across reads of a pending item. Its full source key, including
    /// the recipient of a post, still decides whose delivery settles.
    pub fn message_id(&self) -> Uuid {
        match self {
            Self::Person { queued_id } => *queued_id,
            Self::Board { post_id, .. } => *post_id,
            Self::Delegation { message_id } => *message_id,
        }
    }
}

/// A candidate helper result offered to a running turn before dispatch.
/// Stores both the clean rendered transcript text and the framed wire text
/// sent to the provider so settlement can verify provider evidence and
/// insert the transcript row atomically with claiming the mailbox Result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DelegationOffer {
    pub offer: InputOffer,
    pub rendered_content: String,
    pub framed_content: String,
    /// Why a hook kept the result from the agent, which is given that instead.
    pub refused: Option<String>,
}

/// A candidate for receipt. No message body or attachment is copied here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputOffer {
    pub turn_id: Uuid,
    /// One-based, in the same numbering as tool calls' provider_round.
    pub round: usize,
    /// Zero-based message index in the prepared request, or within the
    /// ordered input a program confirms taking for its own request.
    pub position: usize,
    pub origin: InputOrigin,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputReceipt {
    pub offer: InputOffer,
    pub request: ReceivedBy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ReceivedBy {
    Attempt {
        id: String,
    },
    /// The program took responsibility for the prompt. It can already
    /// have acted on it but cannot identify which model request saw it.
    SentToProgram {
        program: String,
        after_call_position: Option<i32>,
    },
    /// A generic provider answered this round without reporting attempts.
    Generic,
    /// A program can make several requests within one hosted round. Keep
    /// its confirmed request id and place among this turn's complete calls.
    Program {
        request_id: String,
        sequence: usize,
        after_call_position: Option<i32>,
    },
}

/// A request that produced a response. Its contents still have to prove
/// which inputs travelled. A wrapper can change even the final preview.
pub struct AnsweredRequest<'a> {
    turn_id: Uuid,
    record: &'a Value,
    generic: bool,
    pub request: &'a Value,
}

impl AnsweredRequest<'_> {
    /// Whether the attempt ended before its response was complete, having
    /// contributed something of it, which may be reasoning alone.
    pub fn broke_off(&self) -> bool {
        !self.generic && self.record["outcome"] != "succeeded"
    }

    /// Match the offered item against the actual body in this provider's
    /// format. Ambiguous matches (for example, the same words in an older
    /// message) leave the offer pending.
    ///
    /// A generic request retains whole messages. Here `expected` is the
    /// admitted message, masked in the same way as the stored request.
    ///
    /// ```
    /// use swage_storage::request_input::{AnsweredRequest, InputOffer, InputReceipt};
    /// use swage_core::ChatMessage;
    ///
    /// fn generic(answer: &AnsweredRequest<'_>, offer: &InputOffer, expected: &ChatMessage)
    ///     -> Option<InputReceipt>
    /// {
    ///     answer.receipt(offer, |request| {
    ///         request["provider"] == "generic"
    ///             && expected.id() == offer.origin.message_id()
    ///             && request["body"]["messages"][offer.position] == serde_json::json!(expected)
    ///     })
    /// }
    /// ```
    pub fn receipt(
        &self,
        offer: &InputOffer,
        carries: impl FnOnce(&Value) -> bool,
    ) -> Option<InputReceipt> {
        if self.turn_id != offer.turn_id
            || self.record["round"] != offer.round
            || !carries(self.request)
        {
            return None;
        }
        let request = if self.generic {
            ReceivedBy::Generic
        } else {
            ReceivedBy::Attempt {
                id: self.record["id"].as_str()?.to_owned(),
            }
        };
        Some(InputReceipt {
            offer: offer.clone(),
            request,
        })
    }
}

/// The attempts in a turn's stored snapshot that answered, including an
/// interrupted attempt that contributed output. For a provider reporting
/// no attempts, only the round settling as responded proves its preview.
pub fn answered_requests(
    turn_id: Uuid,
    snapshot: &Value,
    answered: Option<i64>,
) -> Vec<AnsweredRequest<'_>> {
    let attempts = snapshot["provider_attempts"].as_array();
    let mut requests: Vec<_> = attempts
        .into_iter()
        .flatten()
        .filter(|a| match a["outcome"].as_str() {
            Some("succeeded") => true,
            Some("failed" | "interrupted") => a["contributed_output"] == true,
            _ => false,
        })
        .filter_map(|a| {
            Some(AnsweredRequest {
                turn_id,
                record: a,
                generic: false,
                request: a.get("request")?,
            })
        })
        .collect();
    if let Some(round) = answered
        && attempts.is_none_or(|attempts| !attempts.iter().any(|a| a["round"] == round))
    {
        requests.extend(
            snapshot["provider_visible"]["requests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["round"] == round && r["request"]["provider"] == "generic")
                .map(|r| AnsweredRequest {
                    turn_id,
                    record: r,
                    generic: true,
                    request: &r["request"],
                }),
        );
    }
    requests
}
