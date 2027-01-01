//! What became of a tool call whose turn was stopped while it was in
//! dispatch.
//!
//! The turn's stop is raised on the call's
//! [`CallStop`](swage_tool::call_stop::CallStop), whose module gives the
//! whole exchange. Here is the end that holds the stop: it raises it, waits
//! for an answer only where something attends the call and only as long as
//! that module allows, and reads the answer as one of two things.
//!
//! An answered call goes back to the dispatch's caller as the dispatch's
//! own return, so the path that records every call's result records this
//! one, with the masking, the result's images and the closing event that
//! path gives any call. The turn stays stopped: that path's next look at
//! the turn's stop ends it before another call or another model request.
//! Only a cut-off call is settled by the stop itself.

use std::future::Future;
use std::pin::Pin;

use swage_core::ToolError;
use swage_protocol::client::conversation::ToolExecution;
use swage_tool::output::ToolOutput;

use crate::context::AgentToolContext;

/// A call as its turn's stop left it.
#[derive(Debug)]
pub(crate) enum StoppedCall {
    /// The call answered the stop with its own return, a result or a
    /// failure, as its dispatch returned it: it had finished before the
    /// stop reached its work, or it stopped that work part-way and returned
    /// what the work did, its execution saying it was cancelled.
    Answered(Result<ToolOutput, ToolError>),
    /// The stop cut the call off, at the stage its record takes.
    CutOff(ToolExecution),
}

/// Stop the call `ctx` serves, whose `dispatch` is still pending, and say
/// what became of it. The dispatch is not polled where nothing attends the
/// call's stop, nor after the answer is due; dropping it then ends the call.
pub(crate) async fn stop_call(
    ctx: &AgentToolContext,
    mut dispatch: Pin<&mut impl Future<Output = Result<ToolOutput, ToolError>>>,
) -> StoppedCall {
    let answer = match ctx.stop.raise() {
        Some(answer_by) => {
            // Tokio's timeout may poll its inner future first. Once the
            // deadline arrives, do not give dispatch another poll.
            let answer = std::future::poll_fn(|cx| {
                if tokio::time::Instant::now() >= answer_by {
                    std::task::Poll::Ready(None)
                } else {
                    dispatch.as_mut().poll(cx).map(Some)
                }
            });
            tokio::time::timeout_at(answer_by, answer)
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    match (answer, ctx.stop.reported_cut_off()) {
        (Some(Ok(output)), _) => StoppedCall::Answered(Ok(output)),
        // A failure nothing reported as a cut-off is the call's own.
        (Some(Err(error)), None) => StoppedCall::Answered(Err(error)),
        _ => StoppedCall::CutOff(ctx.stop.interrupted_execution()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::json;
    use swage_tool::call_stop::{CutOff, STOP_ANSWER_WAIT};
    use swage_tool::context::ToolContext;

    use super::*;

    fn ctx() -> AgentToolContext {
        AgentToolContext::new("agent", "session", "/tmp")
    }

    /// Run `dispatch` as far as its first wait, where its work is under
    /// way and attending the stop, as a call is before its turn is stopped.
    async fn under_way(
        mut dispatch: Pin<&mut impl Future<Output = Result<ToolOutput, ToolError>>>,
    ) -> bool {
        futures::poll!(dispatch.as_mut()).is_pending()
    }

    fn written() -> ToolOutput {
        ToolOutput {
            execution: ToolExecution::succeeded(),
            result: json!({ "written": true }),
            cost: None,
            duration: Duration::ZERO,
            raw: None,
            delivered: false,
        }
    }

    #[test]
    fn only_files_still_named_by_the_retained_result_are_kept() {
        use swage_tool::output::{PendingOutputs, keep_with_result};

        let mut ctx = ctx();
        let files = PendingOutputs::track(&mut ctx.stop);
        let (kept, names) = std::sync::mpsc::channel();
        for (pointer, path) in [
            ("/stdout_artifact_path", "out"),
            ("/stderr_artifact_path", "err"),
        ] {
            let kept = kept.clone();
            keep_with_result(&ctx, pointer, path, move || kept.send(path).unwrap());
        }
        assert!(names.try_recv().is_err());
        files.retain_named(r#"{"stdout_artifact_path":"out","stderr_artifact_path":"hidden"}"#);
        assert_eq!(names.try_iter().collect::<Vec<_>>(), ["out"]);
    }

    #[tokio::test]
    async fn a_confirmed_exit_survives_a_dropped_result_but_its_file_does_not() {
        use swage_tool::output::{PendingOutputs, keep_with_result};

        let mut ctx = ctx();
        let files = PendingOutputs::track(&mut ctx.stop);
        let tool = ctx.clone();
        let (commit, mut committed) = tokio::sync::oneshot::channel();
        let dispatch = async {
            tool.mark_execution_started();
            tool.stop.report_execution(ToolExecution::failed());
            keep_with_result(&tool, "/stdout_artifact_path", "out", move || {
                commit.send(()).unwrap();
            });
            std::future::pending().await
        };
        tokio::pin!(dispatch);
        assert!(under_way(dispatch.as_mut()).await);
        let stopped = stop_call(&ctx, dispatch).await;
        assert!(matches!(stopped, StoppedCall::CutOff(e) if e == ToolExecution::failed()));
        drop(files);
        assert_eq!(
            committed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
    }

    #[tokio::test]
    async fn a_call_nothing_attends_is_cut_off_without_a_wait() {
        let ctx = ctx();
        ctx.mark_execution_started();
        let dispatch = std::future::pending();
        tokio::pin!(dispatch);

        let asked = Instant::now();
        let stopped = stop_call(&ctx, dispatch).await;

        assert!(asked.elapsed() < STOP_ANSWER_WAIT);
        assert!(
            matches!(stopped, StoppedCall::CutOff(execution) if execution == CutOff::Started.execution()),
            "{stopped:?}"
        );
    }

    #[tokio::test]
    async fn an_attended_call_that_finished_is_answered_with_its_result() {
        let ctx = ctx();
        let dispatch = async {
            let mut stop = ctx.stop.attend();
            stop.raised().await;
            Ok(written())
        };
        tokio::pin!(dispatch);
        assert!(under_way(dispatch.as_mut()).await);

        let stopped = stop_call(&ctx, dispatch).await;

        assert!(
            matches!(&stopped, StoppedCall::Answered(Ok(output)) if output.result["written"] == true),
            "{stopped:?}"
        );
    }

    #[tokio::test]
    async fn an_attended_call_that_reports_a_cut_off_is_settled_at_that_stage() {
        let ctx = ctx();
        ctx.mark_execution_started();
        let dispatch = async {
            let mut stop = ctx.stop.attend();
            stop.raised().await;
            Err(stop.cut_off(CutOff::NotStarted, "file_write"))
        };
        tokio::pin!(dispatch);
        assert!(under_way(dispatch.as_mut()).await);

        let stopped = stop_call(&ctx, dispatch).await;

        assert!(
            matches!(stopped, StoppedCall::CutOff(execution) if execution == CutOff::NotStarted.execution()),
            "{stopped:?}"
        );
    }

    #[tokio::test]
    async fn an_attended_call_that_fails_unreported_keeps_its_own_failure() {
        let ctx = ctx();
        let dispatch = async {
            let mut stop = ctx.stop.attend();
            stop.raised().await;
            Err(ToolError::NotFound {
                name: "file_write".into(),
            })
        };
        tokio::pin!(dispatch);
        assert!(under_way(dispatch.as_mut()).await);

        let stopped = stop_call(&ctx, dispatch).await;

        assert!(
            matches!(
                stopped,
                StoppedCall::Answered(Err(ToolError::NotFound { .. }))
            ),
            "{stopped:?}"
        );
    }

    #[tokio::test]
    async fn dispatch_ready_after_the_deadline_cannot_answer_the_stop() {
        let ctx = ctx();
        ctx.mark_execution_started();
        let _attended = ctx.stop.attend();
        let expires = ctx.stop.raise().unwrap();
        tokio::time::sleep_until(expires).await;
        let result = std::future::ready(Ok(written()));
        tokio::pin!(result);

        let stopped = stop_call(&ctx, result).await;

        assert!(matches!(
            stopped,
            StoppedCall::CutOff(execution) if execution == CutOff::Started.execution()
        ));
    }

    #[tokio::test]
    async fn an_attended_call_that_never_answers_is_cut_off_when_the_answer_is_due() {
        let ctx = ctx();
        let dispatch = async {
            let _attending = ctx.stop.attend();
            std::future::pending().await
        };
        tokio::pin!(dispatch);
        assert!(under_way(dispatch.as_mut()).await);

        let asked = Instant::now();
        let stopped = stop_call(&ctx, dispatch).await;

        assert!(asked.elapsed() >= STOP_ANSWER_WAIT);
        assert!(
            matches!(stopped, StoppedCall::CutOff(execution) if execution == CutOff::NotStarted.execution()),
            "{stopped:?}"
        );
    }
}
