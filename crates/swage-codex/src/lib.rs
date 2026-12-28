//! Codex App Server transport and lifecycle support.
//!
//! This crate deliberately contains no Swage permission or storage policy. It
//! speaks the app-server protocol; the gateway decides what requests mean.

pub mod auth;
mod client;
pub mod fake;
mod protocol;
mod supervisor;

pub use client::{
    AppServerClient, Asked, ClientError, ServerEvent, ServerRequest, ThreadEvent, ThreadEvents,
    Withdrawal,
};
pub use protocol::*;
pub use supervisor::{
    AppServerConfig, AppServerHandle, AppServerSupervisor, RuntimeEvent, SupervisorError,
};
