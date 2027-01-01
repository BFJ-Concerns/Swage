//! Evidence of a loop, shared by live turns and replay of recorded calls.

use std::collections::HashMap;
use swage_protocol::client::conversation::{ToolExecution, ToolOutcome};
use swage_storage::store::{CANCELLED_TOOL_STATUS, INTERRUPTED_TOOL_STATUS};

/// What a settled call says of the agent's attempts, from the status and
/// execution on its record, or `None` where it says nothing: the person said
/// no to it, or it was cut short. The limit on a running turn and the later
/// replay both read a call here, so that a count means the same in each.
pub fn attempt(status: &str, execution: Option<ToolExecution>) -> Option<ToolOutcome> {
    match status {
        "rejected" | CANCELLED_TOOL_STATUS | INTERRUPTED_TOOL_STATUS => return None,
        _ => {}
    }
    match execution {
        Some(execution) if execution.outcome == ToolOutcome::Cancelled => None,
        Some(execution) => Some(execution.outcome),
        None => match status {
            "success" => Some(ToolOutcome::Succeeded),
            "error" => Some(ToolOutcome::Failed),
            "blocked" | "refused" | "expired" | "waiting" => Some(ToolOutcome::Refused),
            _ => None,
        },
    }
}

#[derive(Default)]
pub struct FailureRun {
    counts: HashMap<(String, Vec<u8>), Failures>,
}

/// How often one call did not succeed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Failures {
    pub count: usize,
    /// How many of `count` were stopped before they ran. The rest ended in an
    /// error.
    pub not_run: usize,
}

impl Failures {
    /// Count a call that ended as `outcome`, one that did not succeed.
    pub fn add(&mut self, outcome: ToolOutcome) {
        self.count += 1;
        self.not_run += usize::from(outcome == ToolOutcome::Refused);
    }

    pub fn ended_in_error(self) -> usize {
        self.count - self.not_run
    }
}

pub enum CallProgress {
    Success,
    Failure { count: usize, all_refused: bool },
    Ignored,
}

impl FailureRun {
    /// A successful call (including a successful edit) gives the agent a
    /// fresh attempt. A different failing call does not: two broken commands
    /// tried alternately still form a loop. Rejected is a tool rejecting
    /// its result. A person's decision never gets here ([`attempt`]).
    pub fn observe(
        &mut self,
        tool: &str,
        arguments: &serde_json::Value,
        outcome: ToolOutcome,
    ) -> CallProgress {
        match outcome {
            ToolOutcome::Succeeded => {
                self.counts.clear();
                CallProgress::Success
            }
            ToolOutcome::Cancelled => CallProgress::Ignored,
            ToolOutcome::Failed | ToolOutcome::Refused | ToolOutcome::Rejected => {
                let key = (tool.to_owned(), swage_core::canonical_json_bytes(arguments));
                let failures = self.counts.entry(key).or_default();
                failures.add(outcome);
                CallProgress::Failure {
                    count: failures.count,
                    all_refused: failures.not_run == failures.count,
                }
            }
        }
    }

    /// Break ties by call identity so replay reports the same tool each time.
    pub fn most_repeated(&self) -> Option<(&str, Failures)> {
        self.counts
            .iter()
            .max_by(|(a_key, a), (b_key, b)| a.count.cmp(&b.count).then_with(|| b_key.cmp(a_key)))
            .map(|((tool, _), failures)| (tool.as_str(), *failures))
    }
}
