//! Resuming a run from its journal.
//!
//! An interrupted run, and a parked one whose wake is due, is launched
//! again from its recorded source and arguments. The wake loop resumes
//! every run that is owed one, at startup and on a tick.
