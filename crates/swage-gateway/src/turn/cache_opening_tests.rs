//! How far a conversation's next request opens with exactly what its last
//! one sent, which is as far as a provider's prompt cache can serve it.

use swage_core::{FinishReason, StreamChunk};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::make_state_with_capturing_tools;

/// A turn that called a tool and answered, then the next turn: the next
/// turn's request repeats the last request of the turn before it, message
/// for message, up to the tool's result, and offers the same tools. A
/// whole result goes back in its replay envelope, which holds the result
/// the turn was given, so the opening parts there; everything after it is
/// repeated as it was sent.
#[tokio::test]
async fn the_next_turn_opens_with_what_the_last_request_sent() {
    let (state, session_id, captured) = make_state_with_capturing_tools(vec![
        vec![
            StreamChunk::Delta {
                content: "I will use echo.".into(),
            },
            StreamChunk::ToolUse {
                call_id: "opening-call".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "echoed"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "It said echoed.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Again, echoed.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ])
    .await;
    for prompt in ["Use echo", "And what did it say?"] {
        process_turn(
            &state,
            session_id,
            None,
            prompt,
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("the turn completes");
    }

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 3, "a tool round, its answer, the next turn");
    // A message's id and the time it was made are Swage's own and reach no
    // provider; everything else is what an adapter sends.
    let as_sent = |request: &swage_core::CompletionRequest| -> Vec<serde_json::Value> {
        request
            .messages
            .iter()
            .map(|message| {
                let mut message = serde_json::to_value(message).unwrap();
                let fields = message.as_object_mut().unwrap();
                fields.remove("id");
                fields.remove("created_at");
                message
            })
            .collect()
    };
    let (last, next) = (as_sent(&requests[1]), as_sent(&requests[2]));
    assert!(
        next.len() > last.len(),
        "the next turn adds to the conversation"
    );
    let result_at = requests[1]
        .messages
        .iter()
        .position(|message| {
            message.tool_replay().is_some_and(|replay| {
                replay
                    .iter()
                    .any(|part| matches!(part, swage_core::ToolReplayPart::ToolResult { .. }))
            })
        })
        .expect("the turn's last request carries the tool's result");
    for position in (0..last.len()).filter(|position| *position != result_at) {
        assert_eq!(
            last[position], next[position],
            "message {position} differs between turns"
        );
    }
    let result = |request: &swage_core::CompletionRequest| {
        request.messages[result_at]
            .tool_replay()
            .unwrap()
            .iter()
            .find_map(|part| match part {
                swage_core::ToolReplayPart::ToolResult {
                    call_id,
                    content,
                    is_error,
                    ..
                } => Some((call_id.clone(), content.clone(), *is_error)),
                _ => None,
            })
            .unwrap()
    };
    let (given, replayed) = (result(&requests[1]), result(&requests[2]));
    assert_eq!((&given.0, given.2), (&replayed.0, replayed.2));
    let envelope: swage_core::CompactToolReplay =
        serde_json::from_str(&replayed.1).expect("a whole result replays as its envelope");
    assert_eq!(envelope.preview, given.1);
    assert!(!envelope.truncated);
    assert_eq!(requests[1].tool_definitions, requests[2].tool_definitions);
    // The tool round within the first turn opens as the turn's first
    // request did.
    let first = as_sent(&requests[0]);
    assert_eq!(first[..], last[..first.len()]);
}
