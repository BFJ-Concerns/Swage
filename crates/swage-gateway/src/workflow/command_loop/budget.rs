//! Read the run's budget at the script's current journal position.

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::journal_args_hash;

use super::{Outcome, Run};
use crate::workflow::budget::{
    closing_partition_remaining, fallback_agent_usage_before, terminal_budget_reading,
};
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::journal_entry_at;

pub(super) async fn snapshot(run: &mut Run) -> Outcome<Result<Value, String>> {
    let run_id = run.run_id;
    let current_seq = run.take_seq();
    if run.withdraws(journal_entry_at(&run.replay, current_seq)) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let request_json = serde_json::json!({ "budget": "snapshot" });
    let hash = journal_args_hash(&request_json);
    let result = match journal_entry_at(&run.replay, current_seq) {
        Some(entry) if entry.args_hash != hash => Err("NondeterministicReplayError".into()),
        // Replay returns the RECORDED reading: the live counters
        // hold end-state by now, and a script that branched on
        // this value live must branch the same way again.
        Some(entry) if entry.status == "completed" => {
            let reading = entry
                .result
                .clone()
                .ok_or_else(|| "completed budget entry has no result".to_string());
            if reading
                .as_ref()
                .is_ok_and(|reading| reading["winding_down"] == true)
            {
                run.winding_down = true;
                let mut accounting = run.token_budget.lock().await;
                if accounting.closing_limit.is_none() && reading.is_ok() {
                    accounting.closing_limit = Some(
                        fallback_agent_usage_before(&run.replay, current_seq, &run.budget)
                            .0
                            .saturating_add(run.budget.reserved_closing_tokens.unwrap_or(0))
                            .saturating_add(accounting.replayed_working_credit),
                    );
                    accounting.replayed_working_credit = 0;
                    *run.live_budget.lock().expect("live budget reading") =
                        accounting.live_reading(&run.budget);
                }
            }
            reading
        }
        Some(entry) if entry.status == "failed" => Err(entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded budget failure".to_string())),
        existing => {
            let mut accounting = run.token_budget.lock().await;
            let spent = accounting.spent;
            let committed = spent
                .saturating_add(accounting.working_reserved)
                .saturating_add(accounting.closing_reserved);
            let snapshot_starts_wind_down = !run.winding_down
                && accounting.usage_unavailable_calls == 0
                && run
                    .budget
                    .reserved_closing_tokens
                    .filter(|reserve| *reserve > 0)
                    .is_some_and(|reserve| {
                        let working_limit = run
                            .budget
                            .max_total_tokens
                            .unwrap_or(0)
                            .saturating_sub(reserve);
                        working_limit.saturating_sub(committed)
                            < run.working_token_reservation.unwrap_or(0)
                    });
            let reading_winding_down = run.winding_down || snapshot_starts_wind_down;
            let usage_complete = accounting.usage_unavailable_calls == 0;
            let working_remaining = usage_complete
                .then(|| {
                    run.budget.max_total_tokens.map(|limit| {
                        limit
                            .saturating_sub(run.budget.reserved_closing_tokens.unwrap_or(0))
                            .saturating_sub(spent)
                    })
                })
                .flatten();
            let proposed_closing_limit = snapshot_starts_wind_down
                .then(|| spent.saturating_add(run.budget.reserved_closing_tokens.unwrap_or(0)));
            let closing_limit = proposed_closing_limit.or(accounting.closing_limit);
            let remaining = accounting.remaining(run.budget.max_total_tokens, closing_limit);
            let closing_remaining = usage_complete
                .then(|| {
                    closing_partition_remaining(
                        run.budget.max_total_tokens,
                        run.budget.reserved_closing_tokens,
                        closing_limit,
                        spent,
                    )
                })
                .flatten();
            let working_remaining = if !usage_complete {
                None
            } else if reading_winding_down {
                run.budget.max_total_tokens.map(|_| 0)
            } else {
                working_remaining
            };
            let mut reading = serde_json::json!({
                "spent": spent,
                "remaining": remaining,
                "working_remaining": working_remaining,
                "closing_remaining": closing_remaining,
                "winding_down": reading_winding_down,
                "usage_unavailable_calls": accounting.usage_unavailable_calls,
            });
            reading["per_route"] =
                terminal_budget_reading(&accounting, &run.budget)["per_route"].clone();
            let entry_id = match existing {
                Some(entry) => Ok(entry.id),
                None => run
                    .state
                    .create_workflow_journal_intent(NewWorkflowJournalIntent {
                        run_id,
                        seq: current_seq,
                        kind: "budget".into(),
                        args_hash: hash,
                        request: request_json,
                        effect_kind: None,
                        idempotency_key: None,
                        target_kind: None,
                    })
                    .await
                    .map(|intent| intent.id)
                    .map_err(|error| error.to_string()),
            };
            match entry_id {
                Ok(entry_id) => match run
                    .state
                    .complete_workflow_journal_entry(entry_id, reading.clone())
                    .await
                {
                    Ok(_) => {
                        if snapshot_starts_wind_down {
                            run.winding_down = true;
                            accounting.closing_limit = proposed_closing_limit;
                            accounting.replayed_working_credit = 0;
                            *run.live_budget.lock().expect("live budget reading") =
                                accounting.live_reading(&run.budget);
                        }
                        Ok(reading)
                    }
                    Err(error) => Err(error.to_string()),
                },
                Err(error) => Err(error),
            }
        }
    };
    Outcome::Ordered(current_seq, result)
}
