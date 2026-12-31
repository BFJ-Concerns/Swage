//! How a turn's stop reaches a tool call that is still running, and how the
//! call says what became of it.
//!
//! A turn can be stopped while one of its calls is in dispatch. Dropping the
//! dispatch ends the call, and with it everything the call could have said:
//! a write that finished in a sandbox as the stop arrived leaves a changed
//! file under a record that says only that the call was cancelled. A
//! [`CallStop`] carries the stop to whatever is running the call's work, and
//! gives it a short, bounded time to answer before the dispatch is dropped.
//!
//! The parts, and who holds each:
//!
//! - **The context of a raised call carries one `CallStop` for it**
//!   ([`ToolContext::call_stop`](crate::context::ToolContext::call_stop)).
//!   Clones of the context share it. A context that wraps another for a
//!   nested call has none of the wrapped call's: the stop is answered by the
//!   call the turn dispatched. Where that call can wait on a nested call, as
//!   a Python program waits on `swage.shell`, the nested call has a stop of
//!   its own, which the running call raises out of its own time to answer
//!   ([`CallStop::raise_by`]), so the nested call keeps what it had done on
//!   its own record. A context with no stop is one whose call ends by being
//!   dropped.
//! - **Whatever runs the call's work attends the stop**, with
//!   [`CallStop::attend`], for as long as it is able to answer one: an
//!   execution strategy that hands the call to a worker it can ask, or a
//!   tool that can tell what it had done. Attending earns time to answer.
//! - **Whoever holds the turn's stop raises it once**, with
//!   [`CallStop::raise`]. It awaits dispatch for an attended or answered
//!   call until the instant `raise` returned. The wait is
//!   [`STOP_ANSWER_WAIT`] for every call the turn dispatched: the one who
//!   waits sets it, and [`AttendedStop::raised`] hands the same instant to
//!   the one who answers, so neither keeps a clock of its own.
//! - **A call answers by returning what it would have returned**: its
//!   result where it had finished, or, where it stopped its work part-way
//!   and can say what that work did — a command's output up to the stop —
//!   that result, saying it was stopped. The answer leaves through the
//!   dispatcher as any other does, past leak detection and the call hook,
//!   and is recorded by the one path that records a call's result, masked
//!   as every result is. Nothing
//!   is handed to the record around the dispatcher. A strategy that has
//!   received its worker's answer calls `AttendedStop::answered` before
//!   returning so the dispatcher keeps its time to finish handling it.
//! - **A call that was cut off says how far it got**, with
//!   [`AttendedStop::cut_off`], and returns the error that gives it. The
//!   error is the return's shape and nothing reads its text where a stop is
//!   held: whoever raised the stop reads [`CallStop::reported_cut_off`] and
//!   settles the call's record as cancelled at that stage.
//! - **A call that says nothing in time** leaves the execution facts it
//!   reported through [`CallStop::report_execution`]. A tool that can tell
//!   preparation from execution opts into [`Tool::reports_execution_start`](crate::tool::Tool::reports_execution_start).
//!   Report before waiting again, e.g. on observing exit, before draining
//!   output. No result bytes travel with this evidence.
//!
//! An execution strategy answering a stop for a worker it can ask:
//!
//! ```
//! # use serde_json::Value;
//! # use swage_core::ToolError;
//! # use swage_tool::call_stop::CutOff;
//! # use swage_tool::context::ToolContext;
//! # use tokio::time::Instant;
//! # struct Worker;
//! # impl Worker {
//! #     async fn reply(&mut self) -> Result<Value, ToolError> { Ok(Value::Null) }
//! #     async fn cancel(&mut self, _reply_by: Instant) -> Option<Result<Value, ToolError>> { None }
//! # }
//! async fn run(
//!     worker: &mut Worker,
//!     tool_name: &str,
//!     ctx: &dyn ToolContext,
//! ) -> Result<Value, ToolError> {
//!     // A call with no stop to answer ends by being dropped.
//!     let Some(stop) = ctx.call_stop() else {
//!         return worker.reply().await;
//!     };
//!     let mut stop = stop.attend();
//!     let answer_by = tokio::select! {
//!         reply = worker.reply() => {
//!             stop.answered();
//!             return reply;
//!         }
//!         answer_by = stop.raised() => answer_by,
//!     };
//!     // The worker is told to stop, and says within the time left what
//!     // became of this call.
//!     match worker.cancel(answer_by).await {
//!         // It had finished before the cancel reached it: the call's own
//!         // answer, whether a result or a failure.
//!         Some(reply) => {
//!             stop.answered();
//!             reply
//!         }
//!         // It stopped the work part-way, or never said.
//!         None => Err(stop.cut_off(CutOff::Started, tool_name)),
//!     }
//! }
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swage_core::ToolError;
use swage_protocol::client::conversation::{ToolCompletion, ToolExecution};
use tokio::sync::watch;
use tokio::time::Instant;

/// How long a stopped turn waits for an attended call to answer. A turn
/// stopped by the gateway's shutdown has half a second to write its ending,
/// and the wait is spent out of that, so it leaves the larger part for the
/// writes.
pub const STOP_ANSWER_WAIT: Duration = Duration::from_millis(200);

/// How far a call had got when its turn's stop cut it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutOff {
    /// None of the call's work ran.
    NotStarted,
    /// The call's work began, and how much of it took effect is not known.
    Started,
}

impl CutOff {
    /// The execution a call cut off this far is recorded with.
    pub const fn execution(self) -> ToolExecution {
        ToolExecution::cancelled(matches!(self, Self::Started))
    }
}

/// One raised call's stop, shared between the context its work runs under
/// and the code that holds its turn's stop and settles its record.
#[derive(Clone)]
pub struct CallStop {
    shared: Arc<Shared>,
    pub(crate) outputs: Option<std::sync::Weak<crate::output::PendingOutputs>>,
}

struct Shared {
    /// The instant an answer to the stop is due by, once the stop is raised.
    /// Its receivers are the parties attending.
    answer_by: watch::Sender<Option<Instant>>,
    execution: Mutex<Option<ToolExecution>>,
    cut_off: Mutex<Option<CutOff>>,
    answered: AtomicBool,
    took_in_delivered: AtomicBool,
}

impl Default for CallStop {
    fn default() -> Self {
        Self {
            outputs: None,
            shared: Arc::new(Shared {
                answer_by: watch::channel(None).0,
                execution: Mutex::default(),
                cut_off: Mutex::default(),
                answered: AtomicBool::new(false),
                took_in_delivered: AtomicBool::new(false),
            }),
        }
    }
}

impl std::fmt::Debug for CallStop {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CallStop")
            .field("answer_by", &*self.shared.answer_by.borrow())
            .field("attended", &(self.shared.answer_by.receiver_count() > 0))
            .field("cut_off", &self.reported_cut_off())
            .finish_non_exhaustive()
    }
}

impl CallStop {
    /// Report that a call this one made gave it delivered material, such as a
    /// helper's answer. What this call answers may repeat any of that, so the
    /// model is given the answer as delivered material too.
    pub fn report_delivered_material(&self) {
        self.shared.took_in_delivered.store(true, Ordering::Release);
    }

    /// Whether a call this one made gave it delivered material.
    pub fn took_in_delivered_material(&self) -> bool {
        self.shared.took_in_delivered.load(Ordering::Acquire)
    }

    /// Attend the stop for as long as the returned value lives: say that
    /// whoever holds it answers a stop of this call, which is what a stopped
    /// turn waits for.
    pub fn attend(&self) -> AttendedStop {
        AttendedStop {
            answer_by: self.shared.answer_by.subscribe(),
            stop: self.clone(),
        }
    }

    /// Stop the call. Returns the instant its answer is due by where
    /// something attends the stop or has handed a reply to the dispatcher.
    /// The caller awaits the dispatch until then. With neither, the dispatch
    /// can be dropped at once. Raising a stop again changes
    /// nothing: the first instant stands.
    pub fn raise(&self) -> Option<Instant> {
        self.raise_by(Instant::now() + STOP_ANSWER_WAIT)
    }

    /// Stop the call, to be answered by `due`: a nested call stopped out of
    /// the time its running call has to answer. Otherwise as [`Self::raise`].
    pub fn raise_by(&self, due: Instant) -> Option<Instant> {
        self.shared.answer_by.send_if_modified(|answer_by| {
            let first = answer_by.is_none();
            answer_by.get_or_insert(due);
            first
        });
        let awaiting_answer = self.shared.answer_by.receiver_count() > 0
            || self.shared.answered.load(Ordering::Acquire);
        awaiting_answer
            .then(|| *self.shared.answer_by.borrow())
            .flatten()
    }

    /// Record the best evidence available if dispatch is dropped. A handover
    /// that may have started work can report Unknown until the target replies.
    /// Once completion is confirmed a later loss of contact cannot undo it.
    pub fn report_execution(&self, execution: ToolExecution) {
        let mut known = self
            .shared
            .execution
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !known.is_some_and(|e| e.completion == ToolCompletion::Confirmed) {
            *known = Some(execution);
        }
    }

    /// An explicit worker cut-off supersedes a strategy's estimate at
    /// handover. A confirmed result survives even a stop in an output hook.
    pub fn interrupted_execution(&self) -> ToolExecution {
        let known = *self
            .shared
            .execution
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match known {
            Some(e) if e.completion == ToolCompletion::Confirmed => e,
            _ => self
                .reported_cut_off()
                .map(CutOff::execution)
                .or(known)
                .unwrap_or_else(|| CutOff::NotStarted.execution()),
        }
    }

    /// Whether `other` is this same call's stop.
    pub fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// How far the call had got, where whatever ran it said it was cut off
    /// ([`AttendedStop::cut_off`]).
    pub fn reported_cut_off(&self) -> Option<CutOff> {
        *self
            .shared
            .cut_off
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// A call's stop while something able to answer it is running the call.
pub struct AttendedStop {
    stop: CallStop,
    answer_by: watch::Receiver<Option<Instant>>,
}

impl AttendedStop {
    /// Wait for the call's turn to be stopped, and return the instant the
    /// answer is due by. Safe to drop and wait on again, as a `select!`
    /// branch does, and returns at once where the stop was raised already.
    pub async fn raised(&mut self) -> Instant {
        let raised = self.answer_by.wait_for(Option::is_some).await;
        match raised.map(|answer_by| *answer_by) {
            Ok(Some(answer_by)) => answer_by,
            // This value keeps the sending half alive, so the wait ends no
            // other way.
            _ => std::future::pending().await,
        }
    }

    /// Give the dispatcher time to finish handling a reply already received.
    /// The strategy can drop its subscription once it has the reply.
    pub fn answered(self) {
        self.stop.shared.answered.store(true, Ordering::Release);
    }

    /// Say the stop cut the call off at `how_far`, and make the error its
    /// execution returns in place of an answer.
    pub fn cut_off(&self, how_far: CutOff, tool_name: &str) -> ToolError {
        *self
            .stop
            .shared
            .cut_off
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(how_far);
        let error = ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: "the call was stopped with its turn before it finished".to_owned(),
        };
        match how_far {
            CutOff::NotStarted => error.before_execution(),
            CutOff::Started => error.execution_uncertain(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::conversation::{ToolCompletion, ToolExecutionStage, ToolOutcome};

    #[tokio::test(start_paused = true)]
    async fn a_stop_nothing_attends_is_not_waited_for() {
        let stop = CallStop::default();
        assert_eq!(stop.raise(), None);

        // Attending ends with the value that attended.
        let stop = CallStop::default();
        drop(stop.attend());
        assert_eq!(stop.raise(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_keeps_the_dispatchers_wait_after_attendance_ends() {
        let stop = CallStop::default();
        stop.attend().answered();
        assert_eq!(stop.raise(), Some(Instant::now() + STOP_ANSWER_WAIT));
    }

    #[tokio::test(start_paused = true)]
    async fn an_attended_stop_gives_both_sides_one_instant() {
        let stop = CallStop::default();
        let mut attended = stop.clone().attend();
        let waiting = tokio::spawn(async move { attended.raised().await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        let due = stop.raise().expect("the stop is attended");
        assert_eq!(due, Instant::now() + STOP_ANSWER_WAIT);
        assert_eq!(waiting.await.unwrap(), due);

        // A stop raised again, or attended after it was raised, keeps it.
        tokio::time::advance(Duration::from_millis(50)).await;
        let mut late = stop.attend();
        assert_eq!(stop.raise(), Some(due));
        assert_eq!(late.raised().await, due);
    }

    #[tokio::test]
    async fn a_cut_off_is_read_by_whoever_raised_the_stop() {
        let stop = CallStop::default();
        assert_eq!(stop.reported_cut_off(), None);

        let error = stop.attend().cut_off(CutOff::NotStarted, "file_write");
        assert_eq!(stop.reported_cut_off(), Some(CutOff::NotStarted));
        assert!(matches!(error, ToolError::BeforeExecution { .. }));

        let not_started = CutOff::NotStarted.execution();
        assert_eq!(not_started.outcome, ToolOutcome::Cancelled);
        assert_eq!(not_started.stage, ToolExecutionStage::NotStarted);
        assert_eq!(not_started.completion, ToolCompletion::NotRun);
        let started = CutOff::Started.execution();
        assert_eq!(started.stage, ToolExecutionStage::Started);
        assert_eq!(started.completion, ToolCompletion::Unknown);
    }
}
