//! Following one submission: a stream that carries a single submitted
//! request from its acceptance to its ending, for a client that is not a
//! view of its conversation.
//!
//! The conversation socket ([`super::websocket`]) is a view: it shows
//! everything its conversation does, and one client holds it at a time. A
//! follow stream holds nothing. It carries one submission and only what
//! concerns that submission, any number of them may be open on one
//! conversation, and none refuses a view or is refused because of one. The
//! CLI and programmatic clients follow their submissions here.
//!
//! # The exchange
//!
//! The follower opens a WebSocket at [`TURN_FOLLOW_PATH`], admitted as any
//! socket to the gateway is. The gateway sends `ready` with the ID to
//! poll if the connection drops. The client then sends one submission frame.
//!
//! The gateway replies `accepted` or `not_accepted`. After acceptance it
//! sends `started` when execution begins, followed by tokens and any
//! approval events. `requeued` reports a provisional admission returned to
//! the queue. If that input later runs, it receives `started` at that point.
//! An input discarded before execution receives no `started`.
//!
//! The last frame is `ended`, with the settled result, or `record_lost`,
//! with the audit failure. If the socket drops first, poll
//! `GET /api/turns/{turn_id}` using the ID from `ready`. A connection closing
//! during submission may leave no record if the gateway did not accept it.
//! Closing the stream leaves any accepted submission queued or running.
//!
//! The submission joins the conversation's queue and runs unattended like
//! `POST /api/turns`. A follower holds no conversation view and answers no
//! approval questions on the stream.
//!
//! A new thing a follower is told is a new variant of [`TurnFollowEvent`],
//! placed in the order above.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::approval::ApprovalDecisionValue;
use super::error::ApiErrorBody;
use super::turn::{SubmitTurnRequest, TurnPollResponse, TurnStateView};
use crate::hosting::ApprovalSummary;

/// Where a follower opens its WebSocket.
pub const TURN_FOLLOW_PATH: &str = "/api/turns/follow";

/// The frame a follower sends, once, as the first on its stream.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum TurnFollowRequest {
    /// Make this submission and follow it. The request is the one
    /// `POST /api/turns` takes and is judged as that route judges it.
    Submit { request: SubmitTurnRequest },
}

/// A frame the gateway sends on a follow stream. Every frame is about the
/// one submission the stream was opened with.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum TurnFollowEvent {
    /// The gateway reserved an ID for this connection's submission.
    Ready { turn_id: Uuid },
    /// The gateway holds the submission.
    Accepted {
        /// Names the submission for the whole of its life: the ID to poll,
        /// and the ID of the turn it runs as.
        turn_id: Uuid,
        /// The thread that took the submission, as the gateway resolved it.
        thread_id: Uuid,
        /// `pending` where its turn opened at once; `queued` where it is
        /// held behind a running turn or earlier messages.
        state: TurnStateView,
    },
    /// The gateway did not take the submission, for the reason a failed
    /// `POST /api/turns` would have given. Nothing was queued or run.
    NotAccepted { error: ApiErrorBody },
    /// The submission's turn has opened; live output may follow.
    Started,
    /// A provisional admission returned the submission to the queue.
    Requeued,
    /// The provider stopped the reply early.
    Incomplete { reason: String },
    /// The gateway could not keep a complete audit record for this turn.
    RecordLost { message: String },
    /// A piece of the reply's text, in the order the model produced it, with
    /// registered secrets masked. Where an output schema or a hook may settle
    /// the reply on other words, the recorded reply comes whole before `ended`.
    Token { content: String },
    /// The turn raised a question and waits for a person's answer. The
    /// question is the one `GET /api/approvals` lists.
    ApprovalRequired { approval: ApprovalSummary },
    /// A question the turn raised no longer waits.
    ApprovalSettled {
        approval_id: Uuid,
        /// The person's verdict. Absent where nobody answered: the
        /// question's timer ran out, or its turn was stopped.
        decision: Option<ApprovalDecisionValue>,
    },
    /// The submission has ended, and this is what became of it. The last
    /// frame of the stream.
    Ended { outcome: TurnPollResponse },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_submit_frame_wraps_the_http_submission_body() {
        let frame: TurnFollowRequest = serde_json::from_value(json!({
            "type": "submit",
            "request": {
                "conversation_id": "5b1f0a57-0f6f-4a4e-9a54-2f0f1f0c3d11",
                "message": "Summarise this conversation.",
                "model": "fast"
            }
        }))
        .expect("a submit frame parses");

        let TurnFollowRequest::Submit { request } = frame;
        assert_eq!(request.message, "Summarise this conversation.");
        assert_eq!(request.model.as_deref(), Some("fast"));
    }

    #[test]
    fn the_submit_frame_rejects_what_the_http_submission_rejects() {
        let error = serde_json::from_value::<TurnFollowRequest>(json!({
            "type": "submit",
            "request": {
                "conversation_id": "5b1f0a57-0f6f-4a4e-9a54-2f0f1f0c3d11",
                "message": "hello",
                "focus_hint": "out of band"
            }
        }))
        .expect_err("an unknown submission field must be rejected");

        assert!(error.to_string().contains("focus_hint"), "{error}");
    }

    /// One whole exchange as the gateway writes it: a submission that waits
    /// in the queue, runs, asks a question a person approves, and completes.
    #[test]
    fn a_followed_submission_reads_from_acceptance_to_its_ending() {
        let turn_id = "0d6f2c1e-58a3-4e0b-9d57-6a1c2b7e9f40";
        let approval_id = "c7a9e6b2-3f14-4d8a-8b06-1e5d9a4c2f73";
        let frames = [
            json!({"type": "ready", "turn_id": turn_id}),
            json!({
                "type": "accepted",
                "turn_id": turn_id,
                "thread_id": "a3c1d5e7-9b2f-4c68-8e0a-7d4f6b1c2e95",
                "state": "queued"
            }),
            json!({"type": "requeued"}),
            json!({"type": "started"}),
            json!({"type": "token", "content": "Checking the "}),
            json!({
                "type": "approval_required",
                "approval": {
                    "id": approval_id,
                    "turn_id": turn_id,
                    "agent_id": "assistant",
                    "subject": {"kind": "tool_call", "tool": "shell"},
                    "offered": ["once", "session"],
                    "tool_name": "shell",
                    "tool_arguments": {"command": "git status"},
                    "prompt": "Run a shell command?",
                    "timeout_at": null,
                    "asked_in_turn": turn_id,
                    "schedule_id": null
                }
            }),
            json!({
                "type": "approval_settled",
                "approval_id": approval_id,
                "decision": "approved"
            }),
            json!({"type": "token", "content": "working tree: clean."}),
            json!({
                "type": "ended",
                "outcome": {
                    "failure_message": null,
                    "turn_id": turn_id,
                    "state": "completed",
                    "assistant_response": "Checking the working tree: clean.",
                    "structured_output": null,
                    "input_tokens": 412,
                    "output_tokens": 9,
                    "delegated_input_tokens": null,
                    "delegated_output_tokens": null,
                    "parent_turn_id": null,
                    "execution_isolation": {"kind": "isolated"}
                }
            }),
        ];

        for frame in frames {
            let event: TurnFollowEvent =
                serde_json::from_value(frame.clone()).expect("the frame parses");
            assert_eq!(
                serde_json::to_value(&event).expect("the frame serialises"),
                frame,
                "the gateway writes the frame as the follower reads it"
            );
        }
    }

    #[test]
    fn a_question_nobody_answered_settles_without_a_decision() {
        let event: TurnFollowEvent = serde_json::from_value(json!({
            "type": "approval_settled",
            "approval_id": "c7a9e6b2-3f14-4d8a-8b06-1e5d9a4c2f73",
            "decision": null
        }))
        .expect("an unanswered settlement parses");

        assert!(matches!(
            event,
            TurnFollowEvent::ApprovalSettled { decision: None, .. }
        ));
    }

    #[test]
    fn a_submission_the_gateway_did_not_take_carries_the_api_error() {
        let frame = json!({
            "type": "not_accepted",
            "error": {
                "code": "not_found",
                "message": "conversation 5b1f0a57-0f6f-4a4e-9a54-2f0f1f0c3d11 not found"
            }
        });
        let event: TurnFollowEvent =
            serde_json::from_value(frame.clone()).expect("the refusal parses");

        assert_eq!(serde_json::to_value(&event).unwrap(), frame);
    }
}
