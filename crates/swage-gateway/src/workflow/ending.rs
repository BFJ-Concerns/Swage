//! How a run ended, and the terminal account of its workers.
//!
//! The ending is read from the run's settled state and its journal. The
//! account names every worker with what became of it, a worker the run's
//! own end cut short as distinct from one that failed, with the results a
//! failed run still holds and the placements it keeps.
