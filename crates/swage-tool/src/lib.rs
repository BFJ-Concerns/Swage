//! Tool system for the Swage framework.
//!
//! Provides the tool execution framework: trait definition, registry with
//! protected namespaces, permission enforcement, rate limiting, JSON schema
//! validation, parameter redaction, and leak detection integration.
//!
//! All tool invocations flow through the dispatch pipeline:
//! registry lookup → argument normalisation → permission check → rate limit →
//! schema validation → execute → leak detection → assemble ToolOutput.

pub mod admission;
pub mod approval_subject;
pub mod call_stop;
pub mod configuration;
pub mod context;
pub mod delegate;
pub mod dispatch;
pub mod filesystem_authority;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures;
pub mod normalisation;
pub mod operation;
pub mod output;
pub mod params;
pub mod permission;
pub mod person_said_no;
pub mod question;
pub mod rate_limit;
pub mod registry;
pub mod result_images;
pub mod run_access;
pub mod session_policy;
pub mod tool;
pub mod validation;
