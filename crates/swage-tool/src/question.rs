//! Questions a running tool can put to the person after its policy calls for an answer.

use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use swage_core::QuestionTimer;
use swage_protocol::client::question::{AnswerScope, QuestionSubject};
use tokio::sync::watch;
use tokio::time::Instant;

/// The action being reviewed, including a nested call's own name and arguments.
/// Its owner, offered scopes and timer come from the execution hosting the tool.
pub struct ToolQuestion {
    pub subject: QuestionSubject,
    pub tool_name: String,
    pub arguments: Value,
    pub prompt: String,
    pub context: Option<Value>,
    /// How long the question waits, where the configuration that called
    /// for it sets that (a tool's own approval entry); `None` takes the
    /// default for its kind.
    pub timeout_secs: Option<u64>,
    /// What happens when it expires, where that configuration sets it.
    pub timeout_policy: Option<swage_core::ApprovalTimeoutPolicy>,
    /// The hook that asks, where one does.
    pub hook_name: Option<String>,
    /// Whether the person is doing now what the question asks of them, where
    /// it asks for more than a yes. Its time stands still while they are.
    pub under_way: Option<watch::Receiver<bool>>,
    /// Ends once what the question is about is gone, so that no answer could
    /// serve, and gives the reason that is recorded. The question is then
    /// taken back, which is neither an answer nor its time running out.
    pub gone: Option<Gone>,
}

/// Ends, with the reason to record, once what a question is about is gone.
pub type Gone = Pin<Box<dyn Future<Output = &'static str> + Send>>;

/// A yes the person gave while nothing was waiting on it, taken for one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakenYes {
    /// The question it was given to, by which it can be given back.
    pub id: uuid::Uuid,
    /// For a login, how often it had been marked to wait for a yes by then
    /// (`CallAdmission::allow`).
    pub login_marks: Option<u32>,
}

/// The time a question has for its answer.
pub struct QuestionClock {
    pub timer: Option<QuestionTimer>,
    time: TimeLeft,
    gone: Option<Gone>,
}

struct TimeLeft {
    /// The time left when the clock last stood still or was set.
    left: Option<Duration>,
    under_way: Option<watch::Receiver<bool>>,
    stopped: bool,
}

/// What a question's clock does while its answer is awaited.
#[derive(Debug, PartialEq, Eq)]
pub enum ClockChange {
    /// The person has begun what the question asks.
    Stopped,
    /// They have left it unfinished, and the time left runs on.
    Running,
    /// The question's time is over.
    RanOut,
    /// What the question is about is gone, for this reason.
    Gone(&'static str),
}

fn date_after(time: Duration) -> Option<DateTime<Utc>> {
    Utc::now().checked_add_signed(chrono::Duration::from_std(time).ok()?)
}

impl From<Option<QuestionTimer>> for QuestionClock {
    fn from(timer: Option<QuestionTimer>) -> Self {
        Self::new(timer, None)
    }
}

impl QuestionClock {
    pub fn new(timer: Option<QuestionTimer>, under_way: Option<watch::Receiver<bool>>) -> Self {
        // A timer too long to end on a date is no timer.
        let timer = timer.filter(|timer| date_after(timer.after).is_some());
        Self {
            time: TimeLeft {
                left: timer.as_ref().map(|timer| timer.after),
                under_way,
                stopped: false,
            },
            timer,
            gone: None,
        }
    }

    /// Have the question end once `gone` does, where it is given.
    pub fn until(mut self, gone: Option<Gone>) -> Self {
        self.gone = gone;
        self
    }

    /// When the question's time runs out as the clock now stands: `None`
    /// where it stands still, and where it has no timer.
    pub fn deadline(&self) -> Option<DateTime<Utc>> {
        self.time
            .left
            .filter(|_| !self.time.stopped)
            .and_then(date_after)
    }

    /// Wait for the clock's next change. None comes where the question has no
    /// timer and what it is about stays.
    pub async fn change(&mut self) -> ClockChange {
        let Some(gone) = &mut self.gone else {
            return self.time.change().await;
        };
        let why = tokio::select! {
            biased;
            why = gone => why,
            change = self.time.change() => return change,
        };
        self.gone = None;
        ClockChange::Gone(why)
    }
}

impl TimeLeft {
    async fn change(&mut self) -> ClockChange {
        let Some(left) = self.left else {
            return std::future::pending().await;
        };
        let Some(under_way) = &mut self.under_way else {
            tokio::time::sleep(left).await;
            return ClockChange::RanOut;
        };
        if self.stopped {
            // With nobody left to say so, nothing is under way.
            if under_way.wait_for(|doing| !doing).await.is_err() {
                self.under_way = None;
            }
            self.stopped = false;
            return ClockChange::Running;
        }
        let began = Instant::now();
        let begun = async {
            if under_way.wait_for(|doing| *doing).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            () = begun => {
                self.stopped = true;
                self.left = Some(left.saturating_sub(began.elapsed()));
                ClockChange::Stopped
            }
            () = tokio::time::sleep(left) => ClockChange::RanOut,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum QuestionError {
    #[error("A tool may ask about a tool call, a location or a site")]
    UnsupportedSubject,
    /// The person said no. A tool that asked while it ran puts these words
    /// in its own error, so they say only how the question ended: what the
    /// call had done by then, and what follows from the no, are for whatever
    /// tells the model that the call failed.
    #[error("The person was asked to allow this and said no")]
    Rejected,
    #[error("The question expired before the action was approved")]
    Expired,
    #[error("What the question was about is gone")]
    Gone,
    /// The question stays with the person, who has not answered it. The asker
    /// goes on without it, and the model reads this whole.
    #[error(
        "The person has been asked to allow this and has not answered yet, so it was not done. \
         Calling again puts no new question. Leave it undone, by any other route too, carry on \
         with what does not depend on it, and say in your reply that it waits for their yes. \
         You are told in a message when they answer"
    )]
    Waiting,
    #[error("This execution cannot receive questions")]
    Unavailable,
}

impl QuestionError {
    /// The error of the call of `tool` that asked about `subject`. A no names
    /// what the person was asked where that is narrower than the call, since
    /// the model never saw the question.
    pub fn into_tool_error(self, tool: String, subject: &QuestionSubject) -> swage_core::ToolError {
        let told = self.to_string();
        match self {
            Self::Waiting => swage_core::ToolError::WaitsForYes { name: tool, told },
            Self::Rejected => swage_core::ToolError::Declined {
                name: tool,
                told: match subject {
                    QuestionSubject::Location { path, access } => format!(
                        "The person was asked whether this call may {access} {path} and said no"
                    ),
                    QuestionSubject::Site { host } => format!(
                        "The person was asked whether the browser may open {host} and said no"
                    ),
                    _ => told,
                },
            },
            _ => swage_core::ToolError::ExecutionFailed {
                name: tool,
                message: told,
            },
        }
    }
}

/// Wait for an answer before continuing the action. Only approval returns
/// success. The tool still needs its ordinary grants to carry out the action.
#[async_trait]
pub trait AskQuestion: Send + Sync {
    async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError>;

    /// Include the mark count at the answer where the gate records login use.
    async fn ask_with_marks(
        &self,
        question: ToolQuestion,
    ) -> Result<(AnswerScope, Option<u32>), QuestionError> {
        self.ask(question).await.map(|scope| (scope, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn a_minute() -> Option<QuestionTimer> {
        Some(QuestionTimer {
            after: MINUTE,
            policy: swage_core::ApprovalTimeoutPolicy::Reject,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_questions_time_stands_still_while_the_person_does_what_it_asks() {
        let (doing, under_way) = watch::channel(false);
        let mut clock = QuestionClock::new(a_minute(), Some(under_way));
        let (first, ()) = tokio::join!(clock.change(), async {
            tokio::time::sleep(Duration::from_secs(45)).await;
            doing.send_replace(true);
        });
        assert_eq!(first, ClockChange::Stopped);
        assert_eq!(clock.deadline(), None);

        let (second, ()) = tokio::join!(clock.change(), async {
            tokio::time::sleep(60 * MINUTE).await;
            doing.send_replace(false);
        });
        let left = Duration::from_secs(15);
        assert_eq!(second, ClockChange::Running);
        assert!(clock.deadline().is_some());

        let began = Instant::now();
        assert_eq!(clock.change().await, ClockChange::RanOut);
        assert_eq!(began.elapsed(), left);
    }

    #[tokio::test(start_paused = true)]
    async fn a_clock_runs_on_once_nobody_can_say_what_is_under_way() {
        let (doing, under_way) = watch::channel(true);
        let mut clock = QuestionClock::new(a_minute(), Some(under_way));
        assert_eq!(clock.change().await, ClockChange::Stopped);
        drop(doing);
        assert_eq!(clock.change().await, ClockChange::Running);
        assert_eq!(clock.change().await, ClockChange::RanOut);
    }

    #[tokio::test(start_paused = true)]
    async fn a_question_ends_when_what_it_is_about_goes_whatever_its_time() {
        for timer in [None, a_minute()] {
            let (_doing, under_way) = watch::channel(false);
            let gone = Box::pin(async {
                tokio::time::sleep(Duration::from_secs(20)).await;
                "it went"
            });
            let mut clock = QuestionClock::new(timer, Some(under_way)).until(Some(gone));
            let began = Instant::now();
            // Whoever waits may look elsewhere meanwhile.
            let looked = tokio::time::timeout(Duration::from_secs(5), clock.change()).await;
            assert!(looked.is_err());
            assert_eq!(clock.change().await, ClockChange::Gone("it went"));
            assert_eq!(began.elapsed(), Duration::from_secs(20));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_question_with_no_timer_has_no_end() {
        let (_doing, under_way) = watch::channel(true);
        for mut clock in [
            QuestionClock::from(None),
            QuestionClock::new(None, Some(under_way)),
        ] {
            assert!(
                tokio::time::timeout(60 * MINUTE, clock.change())
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            QuestionClock::from(a_minute()).change().await,
            ClockChange::RanOut
        );
    }
}
