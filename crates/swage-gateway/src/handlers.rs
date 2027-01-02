//! The gateway's HTTP route handlers, one module for each resource served.
//!
//! [`crate::server`] mounts every handler by its module:
//! `handlers::topics::create_topic`. A handler belongs to the resource it
//! returns or changes, whatever path it is mounted under, so a topic's
//! sessions are in [`conversations`] and its attachments in [`attachments`].
//! A handler extracts the request, calls the gateway module that does the
//! work, and shapes the response; wire types come from `swage-protocol`.
//!
//! Each module's tests are in its own `tests.rs` and drive the router
//! [`crate::server::build_router`] builds. `test_support` holds the fixtures
//! two or more of them share; `tests` holds the tests that cross resources.

pub mod access;
pub mod agent_definitions;
pub mod agent_messages;
pub mod agent_questions;
pub mod approvals;
pub mod attachments;
pub mod browser_pages;
pub mod channels;
pub mod conversations;
pub mod devices;
pub mod directories;
pub mod gateway;
pub mod materials;
pub mod memory;
pub mod operator;
pub mod plugins;
pub mod providers;
pub mod recovery;
pub mod schedules;
pub mod secrets;
pub mod settings;
pub mod skills;
pub mod topics;
pub mod turn_graph;
pub mod turns;
pub mod voice;

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests;
