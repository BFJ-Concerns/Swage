//! One engine generation of a run, from launch to its settled record.
//!
//! A launch replays the journal, starts the command loop and the engine on
//! a thread of its own, and when the engine ends settles the run: its state,
//! terminal budget, terminal account and handover. A parked run gives its
//! generation up and a resumed one starts another, so a generation removes
//! only its own entry from the active runs.
