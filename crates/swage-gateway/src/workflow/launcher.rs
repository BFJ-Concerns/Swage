//! A session's agent starting a run through its tool.
//!
//! `WorkflowLauncher` is what the tool calls: a run by name or from inline
//! source, bounded by what the dispatching session may dispatch, and, where
//! the call waits, the settled run or the run still running once the wait
//! ends.
