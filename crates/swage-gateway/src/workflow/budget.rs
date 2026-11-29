//! Token budgets and route admission.
//!
//! A run's budget is one ledger for the run and one for each provider
//! route it splits out. Admission reserves an estimate before a call and
//! settlement replaces it with what the call spent; a closing reserve is
//! held back for the calls after wind-down. A resumed run rebuilds its
//! ledgers from the journal, and every run ends with a terminal budget
//! entry.
