//! The header used to be applied again on each worker turn. Preserve
//! that behaviour only through the last command the release recorded.
//! A refusal the script caught may itself have left no row, so matching
//! only the rows for successful calls would miss it.

use super::Step;

pub(super) const STEP: Step = Step {
    afterwards: "
        UPDATE workflow_runs SET legacy_worker_options_through = (
            SELECT max(seq) FROM workflow_journal
            WHERE run_id = workflow_runs.id AND kind != 'terminal_budget'
        );",
    ..Step::BY_NAME
};
