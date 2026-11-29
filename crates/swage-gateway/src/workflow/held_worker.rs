//! Workers a script keeps open across calls.
//!
//! A held worker is settled when it is opened: its model, effort, placement
//! and grants. Each later turn is checked against that, its idle time is
//! read against its route's staleness threshold, and every worker still
//! open is closed when its run ends.
