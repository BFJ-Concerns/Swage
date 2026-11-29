//! A workflow a script composes as a child run.
//!
//! The child is a run of its own, found again by its parent and position
//! when the parent replays, so it is resumed and never started twice; its
//! return value is the parent's journalled result.
