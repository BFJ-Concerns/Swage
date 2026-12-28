//! The header used to be applied again on each worker turn. Preserve
//! that behaviour only through the last command the release recorded.
//! A refusal the script caught may itself have left no row, so matching
//! only the rows for successful calls would miss it.

use super::Step;

pub(super) const STEP: Step = Step {
    afterwards: "
        -- A run parked through the released 0.4.0 upgrade kept its
        -- 0.3.0 journal. Every successful 0.4.0 agent result includes
        -- served_family, even when null. Use the last success because
        -- 0.4.0 may itself have resumed and extended an older run.
        UPDATE workflow_runs SET models_json =
            json_set(models_json, '$.predates_role_work', json('true'))
        WHERE json_valid(models_json) AND (
            SELECT json_type(result_json, '$.served_family') IS NULL
            FROM workflow_journal
            WHERE run_id = workflow_runs.id AND kind = 'agent_call'
              AND status = 'completed' AND json_valid(result_json)
              AND json_type(result_json, '$.output') IS NOT NULL
            ORDER BY seq DESC LIMIT 1
        );

        UPDATE workflow_runs SET legacy_worker_options_through = (
            SELECT max(seq) FROM workflow_journal
            WHERE run_id = workflow_runs.id AND kind != 'terminal_budget'
        );",
    ..Step::BY_NAME
};
