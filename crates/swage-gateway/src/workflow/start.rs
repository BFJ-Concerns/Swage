//! Creating a run.
//!
//! Every way a run begins ends in `start_run`, which checks the budget and
//! the arguments, writes the run record and hands it to engine supervision.
//! The HTTP handlers for an inline and a saved run are here, with the saved
//! workflow a step of the turn runs and waits for.
