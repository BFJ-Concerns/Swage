//! The loop owns every unresolved decision and event wait. Checking them
//! here keeps a watcher from taking an event while a sibling parks the run.

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{HostCommand, RunParking};
use crate::state::AppState;
use crate::workflow::hold::settle_answered_hold;
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::replay_order::Answering;
use crate::workflow::run_event::answer_await_event;

pub(in crate::workflow) enum Question {
    Hold {
        id: Uuid,
        cancellation: CancellationToken,
    },
    Event {
        kinds: Vec<String>,
        cancellation: CancellationToken,
    },
}

pub(in crate::workflow) struct Waiting {
    pub question: Question,
    pub entry_id: Uuid,
    pub seq: u64,
    pub heard: Option<CancellationToken>,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

impl Waiting {
    async fn check(&self, state: &AppState, run_id: Uuid) -> Result<Option<Value>, String> {
        match &self.question {
            Question::Event {
                kinds,
                cancellation,
            } => {
                if cancellation.is_cancelled() {
                    return Err(WORK_STOPPED.into());
                }
                answer_await_event(state, run_id, self.entry_id, self.seq, kinds, cancellation)
                    .await
            }
            Question::Hold { id, cancellation } => {
                if cancellation.is_cancelled() {
                    return Err("WorkflowCancelledError: hold cancelled".into());
                }
                settle_answered_hold(state, self.entry_id, *id).await
            }
        }
    }
}

impl RunParking {
    pub(in crate::workflow) fn watching(&self) -> bool {
        self.parked.is_none() && !self.waits.is_empty()
    }

    /// Answer the open waits that can be answered. The run then tries to
    /// sleep on the rest: what kept it awake may have finished since, and
    /// the script need not make another wait that would try.
    pub(in crate::workflow) async fn check_waits(
        &mut self,
        state: &AppState,
        run_id: Uuid,
        commands: &mut mpsc::UnboundedReceiver<HostCommand>,
        tasks: &mut JoinSet<()>,
    ) {
        for wait in std::mem::take(&mut self.waits) {
            if wait.reply.is_closed() {
                continue;
            }
            self.replay_order.ask(wait.seq);
            let answer = match wait.check(state, run_id).await {
                Ok(None) => {
                    self.waits.push(wait);
                    continue;
                }
                Ok(Some(value)) => Ok(value),
                Err(error) => Err(error),
            };
            self.track_reply(&wait.heard);
            Answering::new(
                state.storage.clone(),
                run_id,
                self.replay_order.clone(),
                wait.seq,
                wait.heard,
            )
            .answer(wait.reply, answer, self, tasks)
            .await;
        }
        if let Some(wait) = self.waits.pop() {
            self.wait_for_answer(state, run_id, commands, wait).await;
        }
    }
}

pub(in crate::workflow) enum Wake<'a> {
    Timer(DateTime<Utc>),
    Question(&'a Question),
}

impl RunParking {
    /// Every attended command counts until the script takes its reply,
    /// including an immediate refusal or a replayed answer. The only
    /// exceptions are the unanswered waits we can put to sleep together.
    pub(in crate::workflow) fn track_reply(&mut self, heard: &Option<CancellationToken>) {
        if let Some(token) = heard {
            self.unheard.retain(|prior| !prior.is_cancelled());
            self.unheard.push(token.clone());
        }
    }

    /// A timer is now covered by the armed timers until it is confirmed
    /// or abandoned. A question is covered by the store's park condition
    /// until it has an answer, when we track the reply again.
    pub(in crate::workflow) fn begin_wait(&mut self, heard: &Option<CancellationToken>) {
        self.unheard
            .retain(|token| Some(token) != heard.as_ref() && !token.is_cancelled());
    }

    pub(in crate::workflow) async fn wait_for_answer(
        &mut self,
        state: &AppState,
        run_id: Uuid,
        commands: &mut mpsc::UnboundedReceiver<HostCommand>,
        mut wait: Waiting,
    ) {
        self.begin_wait(&wait.heard);
        let Some(reply) = self
            .park(
                state,
                run_id,
                commands,
                Wake::Question(&wait.question),
                wait.reply,
            )
            .await
        else {
            return;
        };
        wait.reply = reply;
        self.waits.push(wait);
    }

    pub(in crate::workflow) async fn park(
        &mut self,
        state: &AppState,
        run_id: Uuid,
        commands: &mut mpsc::UnboundedReceiver<HostCommand>,
        wake: Wake<'_>,
        reply: oneshot::Sender<Result<Value, String>>,
    ) -> Option<oneshot::Sender<Result<Value, String>>> {
        if !self.unheard.is_empty()
            || !commands.is_empty()
            || !self.deferred.is_empty()
            || !self.armed_timers.is_empty()
        {
            return Some(reply);
        }

        // Only the script can make another command, and only the loop
        // can now answer a wait. Let the script finish this turn before
        // checking the queue and closing admission. If it returned instead,
        // the channel closes and the supervisor takes its result.
        let mut idle = self
            .admission
            .lock()
            .expect("host command admission")
            .script_idle
            .clone();
        if let Some(idle) = &mut idle {
            tokio::select! {
                command = commands.recv() => {
                    self.deferred.extend(command);
                    return Some(reply);
                }
                result = idle.wait_for(|idle| *idle) => {
                    if result.is_err() {
                        return Some(reply);
                    }
                }
            }
        }
        let Ok(attempt) = self.try_park(commands) else {
            return Some(reply);
        };
        let mut holds = vec![];
        let mut kinds = vec![];
        let (timer, question) = match wake {
            Wake::Timer(due) => (Some(due), None),
            Wake::Question(question) => (None, Some(question)),
        };
        for question in self.waits.iter().map(|wait| &wait.question).chain(question) {
            match question {
                Question::Hold { id, .. } => holds.push(*id),
                Question::Event { kinds: awaited, .. } => kinds.extend_from_slice(awaited),
            }
        }
        #[cfg(test)]
        if !holds.is_empty() {
            use crate::workflow::staged_pauses::{
                PAUSE_BEFORE_HOLD_PARK, workflow_pause_test_hook,
            };
            workflow_pause_test_hook::pause(PAUSE_BEFORE_HOLD_PARK, run_id).await;
        }
        let landed = match state
            .storage
            .park_waiting_workflow_run(run_id, timer, &kinds, &holds)
            .await
        {
            Ok(parked) => parked,
            Err(error) => {
                tracing::warn!(%run_id, %error, "could not park workflow run; keeping its engine");
                None
            }
        };
        self.settle_park(attempt, landed, reply)
    }
}
