//! What a model is told when a person was asked for something and said no.
//!
//! An agent can ask from many places: before a call, in the middle of one,
//! from inside a program it wrote, or by naming what it lacks. The no means
//! the same in each, so what follows from it is worded here alone, and each
//! place adds only what was asked.

/// How far the call that is told of the no had got with its own work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    /// None of it was done.
    NotRun,
    /// The call asked part-way, and may have done some of it.
    MayHaveRun,
    /// None of it was done, and nobody was asked about this call: the no was
    /// to an earlier one, and still stands in its way.
    StoppedByAnEarlierNo,
}

/// What the no leaves the model to do.
pub const WHAT_FOLLOWS: &str = "Do not ask again, or reach the same thing another way, unless \
    they tell you to. Do what does not depend on it, and say in your reply what that leaves undone.";

/// The whole of what the model reads of a no. `asked` says what the person
/// was asked and that they said no, since the model never saw the question;
/// it has no final full stop.
pub fn told(asked: &str, work: Work) -> String {
    let done = match work {
        Work::NotRun => "The call did not run.",
        Work::MayHaveRun => {
            "The call may already have done part of its work before they were asked, and that part \
             has not been undone."
        }
        Work::StoppedByAnEarlierNo => "That was before this call, which did not run because of it.",
    };
    format!("{asked}. {done} {WHAT_FOLLOWS}")
}
