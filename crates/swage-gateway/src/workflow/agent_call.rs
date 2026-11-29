//! One worker call, from its resolved options to its settled entry.
//!
//! A call resolves the model, effort, tools and provider route it runs
//! with, refuses below its effort floor, runs the worker's turn in a
//! session of its own, and falls back to a declared model only before any
//! output. Its entry records each attempt, the worker's liveness, and the
//! result or the failure by its kind.
