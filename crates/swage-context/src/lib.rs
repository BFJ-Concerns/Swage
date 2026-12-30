//! Context assembly engine for the Swage platform.
//!
//! Accepts typed content elements, applies token budgets and compaction,
//! and returns assembled context with a structured report. The assembly
//! engine is shared between the gateway and agent runtimes.

pub mod assembly;
pub mod briefing;
pub mod compaction;
pub mod context_program;
pub mod element;
pub mod history;
pub mod js_assembly;
pub mod materials;
pub mod memory;
pub mod named_element;
pub mod opening;
pub mod orientation;
pub mod prompts;
pub mod report;
pub mod skills;
pub mod succession;
pub mod tokeniser;
pub mod tool_discovery;
pub mod tools_without_effect;
pub mod turn_time;
pub mod working_norms;
