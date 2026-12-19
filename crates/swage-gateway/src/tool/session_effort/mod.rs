//! Granted tool for the reasoning effort of the session that calls it.
//!
//! A conversational front on `crate::conversation_effort`, the service the
//! composer's Effort menu reads and changes a conversation's effort
//! through, so an agent's change is kept, recorded and announced as the
//! person's is. The session is always the caller's own: no tool lists
//! sessions, so a call has nowhere to learn another's id.
//!
//! `definition` holds everything the model reads, the shape of each
//! action's result included.

mod definition;

use swage_tool::configuration;

pub struct SessionEffortTool;

const NAME: &str = configuration::SESSION_EFFORT.kind();
