//! Cancelling a run.
//!
//! A cancellation is claimed in the record before it takes effect, so a
//! cancellation and a wake that race settle one way. It settles the entries
//! it caught in flight and writes the run's terminal records.
