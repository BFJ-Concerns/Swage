//! Granted tool for the permission preset of the session a turn runs in.
//!
//! A conversational front on `crate::permission_preset`. The switch it makes
//! is one the running turn makes to its own session, so it takes the
//! session's transition from the turn's admission
//! (`session_authority::Admission::transition`).

mod definition;
