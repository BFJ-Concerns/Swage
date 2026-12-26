//! MCP servers as sources of ordinary Swage tools.
//!
//! The gateway keeps one catalogue per server and authority (including the
//! login and the run's limits). Session assembly reads it without waiting
//! for a server. Both the session and a delegated child select from
//! [`candidates`] before building their own registry. Search can make that
//! selection without putting the whole catalogue in a model request.
//!
//! The gateway implements [`Host`] with the turn's live access, sandbox,
//! stored logins and call record. Only a discovery or an admitted call
//! owns a connection. Keeping a definition in a registry keeps none open.

mod client;
mod tools;

pub use client::{Client, Host, Lease, Questions, Usage, oauth};
/// SDK types for the gateway transport and login adapters.
pub use rmcp;
pub use tools::{Candidate, Listing, candidates, tool_name};
