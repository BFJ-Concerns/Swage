mod arrivals;
mod connection;
mod dispatch;
pub mod error_codes;
mod hold;
mod protocol;
pub(crate) mod work_surface;

pub use arrivals::Arrivals;
#[allow(unused_imports)]
pub(crate) use connection::check_upgrade_preconditions;
pub use connection::ws_handler;
pub use hold::{HeldConversation, Holder, ViewHolds};
pub use protocol::{ClientEvent, SchemaValidationError, ServerEvent};
pub use work_surface::work_surface_ws_handler;

#[cfg(test)]
use crate::state::AppState;
#[cfg(test)]
use axum::http::StatusCode;
#[cfg(test)]
pub(crate) use dispatch::dispatch_client_message;
pub(crate) use dispatch::dispatch_client_message_on_view;
pub(crate) use dispatch::{activate_named_skills, classify_gateway_error, message_skill_names};
#[cfg(test)]
use tokio::sync::{Mutex, mpsc};
#[cfg(test)]
use uuid::Uuid;
#[cfg(test)]
mod attach_tests;
#[cfg(test)]
mod tests;

pub(crate) mod turn_follow;
