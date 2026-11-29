//! The loop that serves a run's host commands in order.
//!
//! One loop per engine generation takes each command, replays its recorded
//! outcome where the journal has one, and otherwise journals the intent and
//! does the work, spawning what may run beside other commands. It owns what
//! spans commands: sequence numbers, the order replayed replies are
//! released in, timers, and asking `parking` whether a wait may park. What
//! an arm does for its own subject is in that subject's module.
