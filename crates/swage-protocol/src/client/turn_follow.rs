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
//! socket to the gateway is, and sends one text frame: a
//! [`TurnFollowRequest`]. The gateway reads no other frame. It answers with
//! [`TurnFollowEvent`] text frames in this order, then closes the stream:
//!
//! 1. `accepted`, naming the submission; or `not_accepted`, after which
//!    nothing follows.
//! 2. `started`, when the submission's turn opens. A submission accepted as
//!    `queued` waits here for as long as the queue holds it.
//! 3. `token`, `approval_required` and `approval_settled`, as the turn
//!    runs.
//! 4. `ended`, carrying what became of the submission.
//!
//! A submission removed from the queue before it ran is told `ended` with
//! no `started` before it.
//!
//! # What the stream promises
//!
//! - **The stream is bound before the submission exists.** The submission
//!   is made on the stream that follows it, so the gateway registers the
//!   follower before it opens or queues the request. No frame precedes
//!   `accepted`, nothing is lost between acceptance and the first output,
//!   and every frame is about this submission: no other turn's output, and
//!   none of the conversation-wide signals a view receives.
//! - **Frames arrive in order with none dropped.** A gateway that cannot
//!   keep that closes the stream.
//! - **`ended` is the record's answer.** It is sent after the ending is
//!   written and carries what `GET /api/turns/{turn_id}` answers from then
//!   on, so the stream's last word and a later poll cannot differ.
//! - **Closing the stream changes nothing.** The submission stays queued or
//!   running and its record is kept. A stream that closes before `ended`
//!   has said nothing about how the submission ends; the follower polls
//!   `GET /api/turns/{turn_id}` to learn it.
//!
//! The submission is otherwise an ordinary one. It joins its conversation's
//! one queue in the order it was accepted, runs as a turn of its own under
//! the ID `accepted` gave, and is shown by an open view of the conversation
//! as any turn is. Its turn has someone following it, so it asks its
//! questions and waits for the answers, where a request made with
//! `POST /api/turns` runs unattended. The follower answers nothing on this
//! stream: a question is answered in the conversation's view or with
//! `POST /api/approvals/{id}`.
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
    /// A piece of the reply's text, in the order the model produced it.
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
            json!({
                "type": "accepted",
                "turn_id": turn_id,
                "thread_id": "a3c1d5e7-9b2f-4c68-8e0a-7d4f6b1c2e95",
                "state": "queued"
            }),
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
                    "timeout_at": null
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
