//! Workflow runs on the gateway: the HTTP surface, the host a script's
//! engine talks to, and the supervision of each detached engine.
//!
//! Each module under `workflow/` owns one part, with its tests beside it in
//! `<module>/tests.rs`:
//!
//! - `resolution`: which workflow a name or id means, authored or carried
//!   by a skill.
//! - `scripts`: the HTTP surface for a topic's saved scripts.
//! - `staffing`: model choices captured in a new run's arguments.
//! - `start`: creating a run, from HTTP or as a step of the turn.
//! - `launcher`: a session's agent starting a run through its tool, and
//!   waiting on it.
//! - `engine_supervision`: one engine generation of a run, from launch to
//!   its settled record.
//! - `host`: the commands a script's engine sends the gateway, and the
//!   channel that carries them.
//! - `command_loop`: the loop that serves those commands in order,
//!   replaying the journal first.
//! - `replay_order`: what a run taken up again hears, and in what order.
//! - `parking`: when a waiting run may give up its engine.
//! - `journal`: the journal's writes, its attempt records and its wire
//!   form.
//! - `budget`: token budgets, route admission and the terminal budget.
//! - `agent_call`: one worker call, from its resolved options to its
//!   settled entry.
//! - `held_worker`: workers a script keeps open across calls.
//! - `worker_placement`: the directory a worker runs in, and its authority
//!   over it.
//! - `captured_sources`: the run's read of the sources its workers
//!   captured.
//! - `hold`: decisions a run raises and waits on.
//! - `board`: membership and discussions within a single run.
//! - `incoming_posts`: what a member worker reads around the posts its
//!   run's board sends it.
//! - `run_event`: events posted to a run, awaited and delivered.
//! - `wake_gate`: the model's verdict on whether pending events are worth a
//!   wake.
//! - `child_run`: a workflow a script composes as a child run.
//! - `effect`: delivering a journalled effect once across a crash.
//! - `ending`: how a run ended, and the terminal account of its workers.
//! - `handover`: what a failed run leaves for whoever picks it up.
//! - `run_naming`: a run and what it asks, each in a line, for lists and
//!   messages.
//! - `run_projection`: a run as its readers see it, in detail and in
//!   lists.
//! - `cancellation`: cancelling a run, and the record of the request.
//! - `resumption`: resuming an interrupted or parked run, and the wake
//!   loop.
//!
//! A module imports what it needs from a sibling by name
//! (`use super::journal::recorded_call`), never by glob. An item is private
//! to its module unless a sibling uses it, when it is `pub(super)`, or the
//! rest of the gateway does, when it keeps its wider visibility and is
//! re-exported by name below: those re-exports are everything the gateway
//! reaches here. `internal` is the one helper every module shares.
//!
//! A test sits with the module that owns what it asserts, whichever entry
//! it drives the run through; `tests.rs` beside this file holds only
//! journeys that run a whole shipped workflow. Fixtures that more than one
//! module's tests use are in `test_support`, and a test stages an
//! interleaving through `staged_pauses`.

use crate::error::ApiError;

mod agent_call;
mod board;
mod budget;
mod cancellation;
mod captured_sources;
mod child_run;
mod command_loop;
mod effect;
mod ending;
mod engine_supervision;
mod handover;
mod held_worker;
mod hold;
mod host;
pub mod incoming_posts;
mod journal;
mod launcher;
mod parking;
mod private_replies;
mod reached_ending;
mod replay_order;
pub(crate) mod resolution;
mod resumption;
mod run_event;
mod run_naming;
mod run_projection;
mod scripts;
mod staffing;
mod start;
mod store_retry;
mod wake_gate;
mod worker_answers;
mod worker_placement;

#[cfg(test)]
mod specialist_tests;
#[cfg(test)]
mod staged_pauses;
#[cfg(test)]
mod test_support;

pub use board::{BoardAccess, BoardCaller};
pub(crate) use board::{
    QUESTION_ANSWERED, board_posts, board_worker, follow_discussion, get_board, get_findings,
    member_address, no_longer_available, post_board,
};
pub use cancellation::cancel_run;
pub(crate) use cancellation::cancel_workflow_run;
pub use hold::answer_hold;
pub use launcher::{GatewayWorkflowLauncher, WorkflowLauncher};
pub use resumption::resume_run;
pub(crate) use resumption::resume_run_for_caller;
pub use run_event::post_run_event;
pub use run_projection::{get_run, get_run_standing, list_runs};
pub(crate) use run_projection::{get_run_for_caller, list_runs_for_caller};
pub use scripts::{create_script, get_script, list_scripts, update_script};
pub use start::{start_inline_run, start_saved_run};
pub use swage_protocol::client::workflow::WorkflowRunListQuery;
pub(crate) use worker_answers::asks_for_work as worker_asks_for_work;

pub(crate) use agent_call::session_agent_display_name;
pub(crate) use engine_supervision::ActiveWorkflowRun;
pub(crate) use hold::{answer_run_hold, hold_projection};
pub(crate) use journal::{
    has_workflow_worker, journal_with_live_workers, resolve_agent_call_attempt,
};
pub(crate) use private_replies::{RunReader, keep_partial_results_from};
pub(crate) use resumption::spawn_workflow_wake_loop;
pub(crate) use run_event::{
    RunEventSource, awaits_event, post_external_run_event, post_for_person,
};
pub(crate) use run_naming::{ListedNames, RunName, question_line};
pub(crate) use run_projection::{dispatching_session, ending_notice, originating_run};
pub(crate) use scripts::list_scripts_for_session;
pub(crate) use start::run_saved_workflow_for_slot;

fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::internal(error.to_string())
}

#[cfg(test)]
mod tests;
