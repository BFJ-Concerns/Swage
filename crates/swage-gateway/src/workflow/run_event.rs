//! Events posted to a run, awaited and delivered.
//!
//! A script posts events and waits for them by kind; an operator or an
//! agent posts from outside, which wakes a parked run. Each event is
//! claimed once, and a delivery records which events it carried.
