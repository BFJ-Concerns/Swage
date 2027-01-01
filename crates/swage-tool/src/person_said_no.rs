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

/// What the no leaves the model to do. It speaks of what the person was asked
/// about, which the sentence before it always names, and never of "the call"
/// or of asking: the same words follow a no where no call failed, and one
/// where the model is told that another tool asks the person for something
/// else. What was asked about is an act in some places and a thing to be had
/// in others, so it says "doing or getting".
pub const WHAT_FOLLOWS: &str = "Their no covers every way of doing or getting what they were \
    asked about, so do not try for it again, by this route or any other, unless they tell you \
    to. Go on with the work that does not depend on it, and say in your reply what is left \
    undone because of it.";

/// The whole of what the model reads of a no. `asked` says what the person
/// was asked and that they said no, since the model never saw the question;
/// it has no final full stop.
pub fn told(asked: &str, work: Work) -> String {
    let done = match work {
        // A call that exists to ask the person did ask, so this does not say
        // that it never ran.
        Work::NotRun => "The call did none of its work.",
        Work::MayHaveRun => {
            "The call may already have done part of its work before they were asked, and that part \
             has not been undone."
        }
        Work::StoppedByAnEarlierNo => {
            "That no was given to an earlier call and still stands in the way of this one: none \
             of this call was done, and the person was not asked again."
        }
    };
    format!("{asked}. {done} {WHAT_FOLLOWS}")
}
