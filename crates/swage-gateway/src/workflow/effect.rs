//! Delivering a journalled effect once across a crash.
//!
//! An effect left started is recovered by its kind: sent again under its
//! idempotency key, or probed for before it is sent again. Its entry
//! settles with the receipt or the failure.
