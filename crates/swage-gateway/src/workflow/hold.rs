//! Decisions a run raises and waits on.
//!
//! A hold names a decision and the answers it accepts. An answer is
//! attributed to whoever gave it; one outside the set is recorded and
//! refused, and one inside settles the hold and wakes the run. The wire
//! form of a hold, with its refused answers, is here.
