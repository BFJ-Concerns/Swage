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
    counts: HashMap<(String, Vec<u8>), (usize, bool)>,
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
                let (count, all_refused) = self.counts.entry(key).or_insert((0, true));
                *count += 1;
                *all_refused &= outcome == ToolOutcome::Refused;
                CallProgress::Failure {
                    count: *count,
                    all_refused: *all_refused,
                }
            }
        }
    }

    /// Break ties by call identity so replay reports the same tool each time.
    pub fn most_repeated(&self) -> Option<(&str, usize)> {
        self.counts
            .iter()
            .max_by(|(a_key, (a, _)), (b_key, (b, _))| a.cmp(b).then_with(|| b_key.cmp(a_key)))
            .map(|((tool, _), (count, _))| (tool.as_str(), *count))
    }
}
