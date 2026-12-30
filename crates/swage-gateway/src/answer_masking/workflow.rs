//! Workflow records carried by conversation events. The recorded states,
//! identifiers and measurements are part of the event contract.

use std::collections::BTreeMap;

use swage_core::secret_masking::mask_record_text;
use swage_protocol::client::workflow::{
    WorkflowAttemptCause, WorkflowBudgetLedger, WorkflowJournalEntry, WorkflowJournalResult,
    WorkflowProviderRoundOutcome, WorkflowRun, WorkflowRunEnding, WorkflowRunHandover,
    WorkflowWorkerTermination,
};

use super::{mask_optional_payload, mask_optional_text, mask_payload};

pub(super) fn mask_run(run: &mut WorkflowRun, secrets: &[String]) {
    for text in [
        &mut run.script_name,
        &mut run.carrying_skill,
        &mut run.task,
        &mut run.source,
        &mut run.error_message,
    ] {
        mask_optional_text(text, secrets);
    }
    mask_route_names(&mut run.budget.per_route, secrets);
    mask_payload(&mut run.args, secrets);
    mask_optional_payload(&mut run.final_output, secrets);
    if let Some(handover) = &mut run.handover {
        match handover {
            WorkflowRunHandover::AuthorError { failure } => {
                mask_record_text(failure, secrets);
            }
            WorkflowRunHandover::Interrupted {
                failure,
                failed_call,
                events,
                ..
            } => {
                mask_record_text(failure, secrets);
                mask_optional_text(&mut failed_call.label, secrets);
                mask_record_text(&mut failed_call.error, secrets);
                for event in events {
                    mask_record_text(&mut event.kind, secrets);
                }
            }
            WorkflowRunHandover::InterruptedUnattributed {
                failure,
                terminal_error,
            }
            | WorkflowRunHandover::ReconstructionFailed {
                failure,
                terminal_error,
                ..
            } => {
                mask_record_text(failure, secrets);
                mask_optional_text(terminal_error, secrets);
            }
        }
    }
    if let Some(account) = &mut run.terminal_account {
        match &mut account.ending {
            WorkflowRunEnding::Threw { error }
            | WorkflowRunEnding::AuthorError { error }
            | WorkflowRunEnding::WoundDown { error }
            | WorkflowRunEnding::InterruptedWithoutResume { reason: error } => {
                mask_record_text(error, secrets);
            }
            WorkflowRunEnding::Returned | WorkflowRunEnding::Cancelled => {}
        }
        for worker in account
            .workers
            .done
            .iter_mut()
            .chain(&mut account.workers.failed)
            .chain(&mut account.workers.cut_short)
            .chain(&mut account.workers.unsettled)
        {
            mask_optional_text(&mut worker.label, secrets);
            mask_optional_text(&mut worker.agent_definition_id, secrets);
            mask_optional_text(&mut worker.placement, secrets);
            if let Some(termination) = &mut worker.termination {
                mask_termination(termination, secrets);
            }
            for cause in &mut worker.redispatch_causes {
                mask_attempt_cause(cause, secrets);
            }
        }
        if let Some(partial) = &mut account.partial_results {
            mask_record_text(&mut partial.reason, secrets);
            for result in &mut partial.results {
                mask_optional_text(&mut result.label, secrets);
                mask_optional_text(&mut result.placement, secrets);
                mask_payload(&mut result.output, secrets);
            }
        }
        if let Some(cancellation) = &mut account.cancellation {
            mask_optional_text(&mut cancellation.actor, secrets);
        }
    }
}

pub(super) fn mask_entry(entry: &mut WorkflowJournalEntry, secrets: &[String]) {
    mask_optional_text(&mut entry.label, secrets);
    mask_optional_text(&mut entry.error_message, secrets);
    mask_payload(&mut entry.request, secrets);
    if let Some(result) = &mut entry.result {
        mask_result(result, secrets);
    }
    if let Some(call) = &mut entry.agent_call {
        mask_optional_text(&mut call.agent_definition_id, secrets);
        mask_optional_text(&mut call.served_model, secrets);
        mask_optional_text(&mut call.provider_route, secrets);
        mask_termination(&mut call.termination, secrets);
        if let Some(dispatch) = &mut call.dispatch {
            mask_record_text(&mut dispatch.prompt, secrets);
            mask_optional_text(&mut dispatch.agent_definition_id, secrets);
            mask_optional_text(&mut dispatch.requested_model, secrets);
            if let Some(placement) = &mut dispatch.placement {
                mask_record_text(&mut placement.path, secrets);
            }
            if let Some(grants) = &mut dispatch.grants {
                for grant in grants {
                    mask_record_text(grant, secrets);
                }
            }
            for attempt in &mut dispatch.attempts {
                mask_attempt_cause(&mut attempt.cause, secrets);
                mask_optional_text(&mut attempt.model, secrets);
            }
        }
        if let Some(rounds) = &mut call.provider_rounds {
            for round in rounds {
                if let WorkflowProviderRoundOutcome::Failed { message } = &mut round.outcome {
                    mask_record_text(message, secrets);
                }
            }
        }
    }
    if let Some(effect) = &mut entry.effect {
        mask_record_text(&mut effect.effect_kind, secrets);
        mask_record_text(&mut effect.target_kind, secrets);
    }
}

fn mask_result(result: &mut WorkflowJournalResult, secrets: &[String]) {
    match result {
        WorkflowJournalResult::AgentCall {
            output,
            working_directory,
            served_model,
            provider_route,
            ..
        } => {
            mask_payload(output, secrets);
            for text in [working_directory, served_model, provider_route] {
                mask_optional_text(text, secrets);
            }
        }
        WorkflowJournalResult::WorkerPlacement {
            path,
            authority_path,
            ..
        } => {
            mask_record_text(path, secrets);
            mask_record_text(authority_path, secrets);
        }
        WorkflowJournalResult::WorkerPlacementList { paths } => {
            for path in paths {
                mask_record_text(path, secrets);
            }
        }
        WorkflowJournalResult::WorkerOpen { creation, .. } => mask_payload(creation, secrets),
        WorkflowJournalResult::WorkerClose { closed_by, .. }
        | WorkflowJournalResult::Effect {
            target: closed_by, ..
        } => {
            mask_record_text(closed_by, secrets);
        }
        WorkflowJournalResult::WorkerStaleness { route, .. } => mask_optional_text(route, secrets),
        WorkflowJournalResult::WorkflowCall { output }
        | WorkflowJournalResult::CapturedSources { sources: output } => {
            mask_payload(output, secrets)
        }
        WorkflowJournalResult::Event {
            event_kind,
            payload,
            ..
        }
        | WorkflowJournalResult::AwaitEvent {
            event_kind,
            payload,
            ..
        } => {
            mask_record_text(event_kind, secrets);
            mask_payload(payload, secrets);
        }
        WorkflowJournalResult::Gate {
            reasoning, events, ..
        } => {
            mask_record_text(reasoning, secrets);
            mask_payload(events, secrets);
        }
        WorkflowJournalResult::Budget { per_route, .. }
        | WorkflowJournalResult::TerminalBudget { per_route, .. } => {
            mask_route_names(per_route, secrets)
        }
        WorkflowJournalResult::Hold {
            content,
            verdict,
            note,
            ..
        } => {
            mask_record_text(content, secrets);
            mask_optional_text(verdict, secrets);
            mask_optional_text(note, secrets);
        }
        WorkflowJournalResult::WindDown { ledger, .. } => {
            if let WorkflowBudgetLedger::ProviderRoute { provider_route } = ledger {
                mask_record_text(provider_route, secrets);
            }
        }
        WorkflowJournalResult::Log
        | WorkflowJournalResult::Phase
        | WorkflowJournalResult::Timer { .. }
        | WorkflowJournalResult::Board { .. }
        | WorkflowJournalResult::EventDelivery { .. } => {}
    }
}

fn mask_route_names<T>(routes: &mut BTreeMap<String, T>, secrets: &[String]) {
    for (mut name, budget) in std::mem::take(routes) {
        mask_record_text(&mut name, secrets);
        routes.insert(name, budget);
    }
}

fn mask_termination(termination: &mut WorkflowWorkerTermination, secrets: &[String]) {
    match termination {
        WorkflowWorkerTermination::Failed { message } => {
            mask_record_text(message, secrets);
        }
        WorkflowWorkerTermination::CutShort { detail, .. } => mask_optional_text(detail, secrets),
        WorkflowWorkerTermination::Outstanding
        | WorkflowWorkerTermination::Settled
        | WorkflowWorkerTermination::Unsettled => {}
    }
}

fn mask_attempt_cause(cause: &mut WorkflowAttemptCause, secrets: &[String]) {
    match cause {
        WorkflowAttemptCause::ProviderFallback { primary_failure }
        | WorkflowAttemptCause::AfterProviderFailure {
            failure: primary_failure,
        } => {
            mask_record_text(primary_failure, secrets);
        }
        WorkflowAttemptCause::First
        | WorkflowAttemptCause::AfterAnswer
        | WorkflowAttemptCause::AfterInterruption => {}
    }
}
