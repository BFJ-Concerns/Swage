//! What a view opened on a conversation while its turn runs is given of it.

use std::sync::Arc;

use swage_core::StreamChunk;
use swage_protocol::client::websocket::ServerEvent;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{PendingFinalRoundProvider, observe_until};
use crate::state::AppState;

/// A provider whose turn thinks, calls `tool`, thinks and writes again, and
/// is still writing when a view opens.
pub(crate) fn half_written_turn(tool: &str) -> Arc<PendingFinalRoundProvider> {
    let thought = |content: &str| StreamChunk::Reasoning {
        content: content.into(),
        details: None,
    };
    Arc::new(PendingFinalRoundProvider::new(vec![
        vec![
            thought("Read the entries."),
            StreamChunk::ToolUse {
                call_id: "call-1".into(),
                name: tool.into(),
                arguments: serde_json::json!({ "text": "work" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            thought("Compare them."),
            StreamChunk::Delta {
                content: "Two of them".into(),
            },
        ],
    ]))
}

/// Open a view on `session_id` once its half-written turn has got as far as
/// it goes, and check that the view is given the turn whole: its opening
/// first, then the reasoning, the call and the text in the order they came.
/// Returns the turn, and the view's events from there on.
pub(crate) async fn open_half_written_turn(
    state: &AppState,
    session_id: Uuid,
) -> (Uuid, mpsc::UnboundedReceiver<ServerEvent>) {
    let (frames, events) = observe_until(async || {
        let (view, mut events) = mpsc::unbounded_channel();
        state
            .attach_view(session_id, view, vec!["tools".into()])
            .await;
        let frames: Vec<ServerEvent> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        frames
            .iter()
            .any(|frame| matches!(frame, ServerEvent::Token { .. }))
            .then_some((frames, events))
    })
    .await
    .expect("the turn's text reaches the views of its conversation");
    let Some(ServerEvent::Attached {
        running_turn_id: Some(turn_id),
        ..
    }) = frames.first()
    else {
        panic!("the view is told a turn runs: {frames:?}");
    };
    let shown: Vec<String> = frames[1..]
        .iter()
        .filter_map(|frame| match frame {
            ServerEvent::TurnReplayStarted { .. } => Some("replay".into()),
            ServerEvent::TurnStarted {
                turn_id: opened,
                began_ms_ago,
                ..
            } => {
                assert_eq!(opened, turn_id);
                assert!(began_ms_ago.is_some(), "the turn says when it began");
                Some("turn started".into())
            }
            ServerEvent::Reasoning { content } | ServerEvent::Token { content } => {
                Some(content.clone())
            }
            ServerEvent::ToolStart { tool, .. } => Some(format!("{tool} started")),
            ServerEvent::ToolEnd { tool, .. } => Some(format!("{tool} ended")),
            ServerEvent::TurnReplayEnded { .. } => Some("caught up".into()),
            _ => None,
        })
        .collect();
    let tool = shown
        .iter()
        .find_map(|line| line.strip_suffix(" started").filter(|name| *name != "turn"))
        .unwrap_or_default();
    assert_eq!(
        shown,
        [
            "replay",
            "turn started",
            "Read the entries.",
            &format!("{tool} started"),
            &format!("{tool} ended"),
            "Compare them.",
            "Two of them",
            "caught up",
        ]
    );
    (*turn_id, events)
}

/// What a turn that ran on a person's message sends after that message,
/// which it sends first.
pub(crate) async fn next_after_the_request(
    events: &mut mpsc::UnboundedReceiver<ServerEvent>,
) -> Option<ServerEvent> {
    let first = events.recv().await?;
    assert!(
        matches!(first, ServerEvent::RequestRecorded { .. }),
        "the request is shown before what came of it: {first:?}"
    );
    events.recv().await
}
