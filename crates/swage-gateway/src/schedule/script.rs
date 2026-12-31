//! The script a schedule runs before anything else, with no model involved.
//!
//! The script is a shell command of the schedule's own agent
//! ([`run_unattended_command`]): it has that agent's folder, permissions and
//! sandbox, and no others, and is held to the permission presets of the work
//! behind its run as the woken agent is. What it comes to is decided here.
//!
//! A successful script can skip the run by saying on its last line that
//! there is nothing to do. Otherwise a script that is the whole job ends
//! the run itself. Other successful scripts let the run continue, even
//! with no output. A gate can still skip the run before the agent starts.
//! A non-zero exit status or a timeout fails the run.
//!
//! The run's row keeps the script as it ran and what it wrote, from its
//! start, and its ending also lands in `audit_events`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde_json::Value;
use swage_core::GatewayError;
use swage_protocol::client::question::LocationAccess;
use swage_protocol::client::resource::{Resource, ResourceItem, ResourceRefusal};
use swage_protocol::client::schedule::MAX_SCRIPT_TIMEOUT_SECS;
use swage_storage::{
    NewAuditEvent, Schedule, ScheduleRunUpdate, ScheduleScript, ScheduleTrouble, ScriptFollowUp,
    ScriptResult, ScriptRun, SessionPolicy,
};
use swage_tool::run_access::REFUSED;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config_change::RouteCaller;
use crate::state::AppState;
use crate::tool::program_output::split_streams;
use crate::turn::{
    CommandEnding, CommandPlace, HandedWork, UnattendedCommand, run_unattended_command,
};

/// The longest script kept. The shell takes a command as one argument, which
/// Linux holds to 128 KiB.
const MAX_SCRIPT_BYTES: usize = 100_000;

/// How often a running script's run is looked up, to stop a script whose
/// schedule has been deleted.
const RUN_LOOKUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// How much of what a failed script wrote its notice carries, in characters.
const NOTICE_EXCERPT_CHARS: usize = 1_000;

/// What a script came to, for the run that carried it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScriptOutcome {
    NothingToDo,
    /// Pass the output to the check and, if allowed, the agent.
    Wake {
        output: String,
    },
    /// The script was the whole job; this is its output.
    Done {
        output: String,
    },
    Failed {
        /// Why, as the run records it.
        message: String,
        /// Whether whoever the schedule delivers to has been told.
        told: bool,
    },
    /// It was stopped before it finished, by whoever or whatever `message`
    /// says.
    Stopped {
        message: String,
    },
}

pub(super) fn validate_script(script: &ScheduleScript) -> Result<(), GatewayError> {
    let refuse = |message: String| Err(GatewayError::ValidationError(message));
    if script.command.trim().is_empty() {
        return refuse("the schedule's script must not be empty".into());
    }
    if script.command.len() > MAX_SCRIPT_BYTES {
        return refuse(format!(
            "the schedule's script is {} bytes long, and at most {MAX_SCRIPT_BYTES} can be kept: \
             put the rest in a file the script runs",
            script.command.len()
        ));
    }
    if script.command.contains('\0') {
        return refuse(
            "the schedule's script holds a NUL character, which no shell can read".into(),
        );
    }
    if let Some(seconds) = script.timeout_secs
        && !(1..=MAX_SCRIPT_TIMEOUT_SECS).contains(&seconds)
    {
        return refuse(format!(
            "the schedule's script can be given from 1 to {MAX_SCRIPT_TIMEOUT_SECS} seconds to \
             run, not {seconds}"
        ));
    }
    for name in &script.needs {
        name.parse::<Resource>().map_err(|error| {
            GatewayError::ValidationError(format!("what the schedule's script needs: {error}"))
        })?;
    }
    Ok(())
}

/// A script's place among those running, given up when dropped.
struct EnteredScript {
    scripts: RunningScripts,
    schedule_id: Uuid,
}

impl Drop for EnteredScript {
    fn drop(&mut self) {
        self.scripts.entries().remove(&self.schedule_id);
    }
}

/// Refuse a script that holds the value of a stored secret. Swage masks such
/// a value in everything it saves, so the script kept would be another one,
/// which could only fail.
pub(super) fn refuse_stored_secret(
    state: &AppState,
    script: &ScheduleScript,
) -> Result<(), GatewayError> {
    if !state
        .storage
        .registered_secret_values()
        .holds_any(&script.command)
    {
        return Ok(());
    }
    Err(GatewayError::ValidationError(
        "The script holds the value of a secret stored in Swage, so it was not saved. Swage \
         blanks out stored secrets in everything it saves, and without the value the script \
         could only fail. Take the value out, and have the script read it as it runs, from a \
         file its agent can read for instance."
            .into(),
    ))
}

/// The scripts running now, by schedule: each schedule has one run in flight
/// at most, and so one script.
#[derive(Clone, Default)]
pub(crate) struct RunningScripts(Arc<Mutex<HashMap<Uuid, Arc<RunningScript>>>>);

struct RunningScript {
    run_id: Uuid,
    stop: CancellationToken,
    /// Who asked for it to stop.
    stopped_by: Mutex<Option<RouteCaller>>,
}

impl RunningScript {
    fn stopped_by(&self) -> Option<RouteCaller> {
        self.stopped_by
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl RunningScripts {
    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Arc<RunningScript>>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Hold `script` as running until what is returned is dropped.
    fn enter(&self, schedule_id: Uuid, script: Arc<RunningScript>) -> EnteredScript {
        self.entries().insert(schedule_id, script);
        EnteredScript {
            scripts: self.clone(),
            schedule_id,
        }
    }

    /// The run currently executing a script for `schedule_id`, if any.
    pub(super) fn running_run_id(&self, schedule_id: Uuid) -> Option<Uuid> {
        self.entries()
            .get(&schedule_id)
            .map(|running| running.run_id)
    }

    #[cfg(test)]
    pub(super) fn stop(&self, schedule_id: Uuid, by: &RouteCaller) -> Option<Uuid> {
        self.stop_expecting(schedule_id, None, by).ok()
    }

    /// Stop the schedule's script for `by`, refusing to cancel if a different
    /// run is active than `expected_run_id`. Checked atomically under the
    /// running-scripts lock.
    pub(super) fn stop_expecting(
        &self,
        schedule_id: Uuid,
        expected_run_id: Option<Uuid>,
        by: &RouteCaller,
    ) -> Result<Uuid, StopScriptError> {
        let entries = self.entries();
        let Some(running) = entries.get(&schedule_id) else {
            return Err(StopScriptError::NotRunning);
        };
        if let Some(expected) = expected_run_id
            && running.run_id != expected
        {
            return Err(StopScriptError::DifferentRun);
        }
        running
            .stopped_by
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_insert_with(|| by.clone());
        running.stop.cancel();
        Ok(running.run_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StopScriptError {
    NotRunning,
    DifferentRun,
}

/// Run the schedule's script for `run_id`, held to the limits of the run's
/// `work`, record it, and say what it came to. An error here is a record that could not be
/// written: a script that went wrong is an outcome.
pub(super) async fn run_script(
    state: &AppState,
    schedule: &Schedule,
    script: &ScheduleScript,
    run_id: Uuid,
    work: &HandedWork,
) -> Result<ScriptOutcome, GatewayError> {
    let mut record = ScriptRun {
        script: script.clone(),
        started_at: Utc::now(),
        ended_at: None,
        result: None,
        exit_code: None,
        output: String::new(),
        errors: String::new(),
        problem: None,
    };
    let running = Arc::new(RunningScript {
        run_id,
        stop: state.shutdown_signal.child_token(),
        stopped_by: Mutex::default(),
    });
    // Before the record says it runs, so that whoever reads it there can
    // stop it.
    let entered = state
        .running_scripts
        .enter(schedule.id, Arc::clone(&running));
    keep(state, run_id, &record).await?;
    super::notify_schedules_changed(state);

    let ending = run_to_its_end(state, schedule, script, &running, work).await;
    drop(entered);
    let mut judged = judge(script.then, ending);
    // Whoever stopped it was told so, and it may have ended that same moment.
    if running.stopped_by().is_some() {
        judged.result = ScriptResult::Stopped;
        judged.problem = None;
    }
    record.ended_at = Some(Utc::now());
    record.result = Some(judged.result);
    record.exit_code = judged.exit_code;
    record.output = judged.output;
    record.errors = judged.errors;
    record.problem = judged.problem;
    let secrets = state.storage.registered_secret_values();
    secrets.mask(&mut record.output);
    secrets.mask(&mut record.errors);
    secrets.mask_option(&mut record.problem);
    keep(state, run_id, &record).await?;
    // Whoever is looking on is still offered a way to stop it, and what
    // follows the script can take a while.
    super::notify_schedules_changed(state);
    record_ending(state, schedule, &running, &record).await?;
    // Deleting the schedule takes the run with it, and what the script came
    // to is then nobody's: it is neither sent nor given to an agent.
    super::fetch_run(state, run_id).await?;
    if matches!(
        judged.result,
        ScriptResult::NothingToDo | ScriptResult::WakeAgent | ScriptResult::Done
    ) {
        state
            .storage
            .clear_schedule_trouble_told(schedule.id, ScheduleTrouble::ScriptFailed)
            .await?;
    }

    Ok(match judged.result {
        ScriptResult::NothingToDo => ScriptOutcome::NothingToDo,
        ScriptResult::WakeAgent => ScriptOutcome::Wake {
            output: read_wake_line(&record.output).1.to_owned(),
        },
        // Only the false signal suppresses delivery, handled above.
        ScriptResult::Done => ScriptOutcome::Done {
            output: record.output,
        },
        ScriptResult::Failed => {
            let message = format!(
                "The schedule's script failed. {}",
                record.problem.as_deref().unwrap_or_default()
            );
            let comes_again = super::comes_again(state, schedule).await?;
            let told = super::tell_of_trouble(
                state,
                schedule,
                run_id,
                ScheduleTrouble::ScriptFailed,
                &message,
                |secrets| failure_notice(schedule, &record, comes_again, secrets),
            )
            .await?;
            ScriptOutcome::Failed { message, told }
        }
        // Nothing went wrong with the script, so nobody is sent word of it,
        // and a row of failures goes on past it.
        ScriptResult::Stopped => ScriptOutcome::Stopped {
            message: stopped_words(state, &running),
        },
    })
}

/// Why a script was stopped, for the run it was part of.
fn stopped_words(state: &AppState, running: &RunningScript) -> String {
    match running.stopped_by() {
        Some(by) if by.agent().is_some() => {
            "An agent stopped the script before it finished.".into()
        }
        Some(_) => "You stopped the script before it finished.".into(),
        None if state.shutdown_signal.is_cancelled() => {
            crate::shutdown::SCHEDULE_INTERRUPTION_REASON.into()
        }
        None => "The script was stopped before it finished, because what its agent may do was \
                 changed while it ran."
            .into(),
    }
}

async fn keep(state: &AppState, run_id: Uuid, record: &ScriptRun) -> Result<(), GatewayError> {
    state
        .storage
        .update_schedule_run(
            run_id,
            ScheduleRunUpdate {
                script: Some(record.clone()),
                ..Default::default()
            },
        )
        .await?;
    Ok(())
}

/// Where what a schedule does with no model involved runs.
pub(super) fn command_place(schedule: &Schedule) -> CommandPlace {
    match &schedule.session_policy {
        SessionPolicy::Fresh { topic_id, agent_id } => CommandPlace::Topic {
            topic_id: topic_id.expect("stored fresh policy has a scope id"),
            agent_id: agent_id.clone(),
            folder: schedule.id,
        },
        SessionPolicy::Continuation { session_id } => CommandPlace::Session(*session_id),
    }
}

/// Run the script until it ends, is stopped, or its run is gone with the
/// schedule it belonged to.
async fn run_to_its_end(
    state: &AppState,
    schedule: &Schedule,
    script: &ScheduleScript,
    running: &RunningScript,
    work: &HandedWork,
) -> Result<CommandEnding, GatewayError> {
    let RunningScript { run_id, stop, .. } = running;
    let place = command_place(schedule);
    let mut command = crate::heap_future::build(|| {
        run_unattended_command(
            state,
            place,
            UnattendedCommand {
                command: &script.command,
                timeout_secs: script.timeout_secs,
                needs: &script.needs,
                schedule_run: *run_id,
                schedule_id: schedule.id,
                work,
                called: "scheduled script",
            },
            stop,
        )
    });
    loop {
        tokio::select! {
            biased;
            ending = &mut command => return ending,
            () = tokio::time::sleep(RUN_LOOKUP_INTERVAL) => {
                if matches!(state.storage.get_schedule_run(*run_id).await, Ok(None)) {
                    stop.cancel();
                }
            }
        }
    }
}

/// A script's ending, read.
#[derive(Debug, PartialEq, Eq)]
struct Judged {
    result: ScriptResult,
    exit_code: Option<i32>,
    output: String,
    errors: String,
    problem: Option<String>,
}

fn judge(then: ScriptFollowUp, ending: Result<CommandEnding, GatewayError>) -> Judged {
    let nothing_written = |result, problem| Judged {
        result,
        exit_code: None,
        output: String::new(),
        errors: String::new(),
        problem,
    };
    let ran = match ending {
        Ok(CommandEnding::Ran(ran)) => ran,
        Ok(CommandEnding::NotRun(why)) => return nothing_written(ScriptResult::Failed, Some(why)),
        Ok(CommandEnding::Stopped) => return nothing_written(ScriptResult::Stopped, None),
        Err(error) => {
            return nothing_written(
                ScriptResult::Failed,
                Some(format!("It could not be started: {error}")),
            );
        }
    };
    let (output, errors) = split_streams(&ran);
    let exit_code = ran["exit_code"]
        .as_i64()
        .and_then(|code| i32::try_from(code).ok());
    // The status is what counts: a result with none is one whose end is not
    // known to have been good.
    let result = match (exit_code, then) {
        _ if ran["stopped"] == true => ScriptResult::Stopped,
        (Some(0), _) if read_wake_line(output).0 == Some(false) => ScriptResult::NothingToDo,
        (Some(0), ScriptFollowUp::DeliverOutput) => ScriptResult::Done,
        (Some(0), ScriptFollowUp::WakeAgent) => ScriptResult::WakeAgent,
        _ => ScriptResult::Failed,
    };
    Judged {
        result,
        exit_code,
        output: output.to_owned(),
        errors: errors.to_owned(),
        problem: (result == ScriptResult::Failed).then(|| {
            let mut words = problem_words(&ran, exit_code);
            if let Some(kept) = kept_from_words(&ran) {
                words.push(' ');
                words.push_str(&kept);
            }
            words
        }),
    }
}

/// Why a script that ran counts as failed.
fn problem_words(ran: &Value, exit_code: Option<i32>) -> String {
    if ran["timed_out"] == true {
        return match ran["timeout_secs"].as_f64() {
            Some(1.0) => "It was still running after 1 second, its limit, and was stopped.".into(),
            Some(seconds) => {
                format!("It was still running after {seconds} seconds, its limit, and was stopped.")
            }
            None => "It ran out of time and was stopped.".into(),
        };
    }
    if let Some(signal) = ran["signal"].as_i64() {
        return format!("It was ended by signal {signal}.");
    }
    match exit_code {
        Some(126) => {
            "It ended with exit status 126, which usually means a file in it could not be run."
                .into()
        }
        Some(127) => {
            "It ended with exit status 127, which usually means a command in it was not found."
                .into()
        }
        Some(code) => format!("It ended with exit status {code}."),
        None => ran["diagnostic"]
            .as_str()
            .unwrap_or("How it ended is not known.")
            .to_owned(),
    }
}

/// What Swage kept a script from, and how a person opens a folder to it.
/// Without this its own errors blame the machine. A script has what it names
/// that waits for no yes, and is told how to come by the yes where one is
/// needed; and a schedule the person changes is held to its maker no longer.
fn kept_from_words(ran: &Value) -> Option<String> {
    let refusal: ResourceRefusal = serde_json::from_value(ran.get(REFUSED)?.clone()).ok()?;
    let (mut folders, mut others) = (Vec::new(), Vec::new());
    for lacked in refusal.lacks {
        match lacked.name.parse::<Resource>().map(|lacked| lacked.item) {
            Ok(ResourceItem::Folder { path, .. }) => folders.push(path),
            _ => others.push(lacked.name),
        }
    }
    let mut said = Vec::new();
    if !folders.is_empty() || others.is_empty() {
        let named = |folder: &String| {
            format!(
                "`{}`",
                Resource::folder(folder.as_str(), LocationAccess::Write)
            )
        };
        let (at, it, names) = match folders.as_slice() {
            [] => (
                "a folder its output does not name".to_owned(),
                "it",
                "that folder, as in `folder:~/notes`,".to_owned(),
            ),
            [one] => (one.clone(), "it", named(one)),
            several => (
                several.join(" and "),
                "them",
                several.iter().map(named).collect::<Vec<_>>().join(" and "),
            ),
        };
        said.push(format!(
            "Swage kept it from writing in {at}. To allow {it}, edit the schedule and add {names} \
             under “What it needs”."
        ));
    }
    if !others.is_empty() {
        said.push(format!("Swage kept it from {}.", others.join(" and ")));
    }
    Some(said.join(" "))
}

/// What a script says on its last line about waking the agent, and what it
/// wrote without that line: `{"wakeAgent": false}` for nothing to do. A line
/// that holds anything besides is something the script wrote for its reader,
/// and is output like the rest.
fn read_wake_line(output: &str) -> (Option<bool>, &str) {
    let written = output.trim_end();
    let start = written.rfind('\n').map_or(0, |end| end + 1);
    let said = serde_json::from_str::<serde_json::Map<String, Value>>(written[start..].trim())
        .ok()
        .filter(|line| line.len() == 1)
        .and_then(|line| {
            line.get("wakeAgent")
                .or_else(|| line.get("wake_agent"))
                .and_then(Value::as_bool)
        });
    match said {
        Some(wake) => (Some(wake), written[..start].trim_end()),
        None => (None, output),
    }
}

/// A script's ending is a decision no SQL trigger can see, so it gets an
/// audit event beside the record on the run row, as a gate's verdict does.
async fn record_ending(
    state: &AppState,
    schedule: &Schedule,
    running: &RunningScript,
    record: &ScriptRun,
) -> Result<(), GatewayError> {
    let took = record.ended_at.map(|ended| ended - record.started_at);
    let summary = match record.result {
        Some(ScriptResult::NothingToDo) => "schedule script found nothing to do",
        Some(ScriptResult::WakeAgent) => "schedule script finished successfully",
        Some(ScriptResult::Done) => "schedule script did the whole job",
        Some(ScriptResult::Stopped) => "schedule script was stopped",
        Some(ScriptResult::Failed) | None => "schedule script failed",
    };
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "schedule_run".into(),
            entity_id: running.run_id.to_string(),
            event_kind: "script_ended".into(),
            summary: summary.into(),
            metadata: serde_json::json!({
                "schedule_id": schedule.id,
                "result": record.result,
                "then": record.script.then,
                "exit_code": record.exit_code,
                "problem": record.problem,
                "stopped_by": running.stopped_by().map(|by| by.author().to_owned()),
                "duration_ms": took.map(|took| took.num_milliseconds()),
            }),
        })
        .await?;
    Ok(())
}

fn failure_notice(
    schedule: &Schedule,
    record: &ScriptRun,
    comes_again: bool,
    secrets: &[String],
) -> String {
    let name = super::name_in_notice(schedule, secrets);
    let mut notice = format!(
        "The script for the schedule “{name}” failed.\n\n{}",
        record.problem.as_deref().unwrap_or_default()
    );
    let wrote = [&record.errors, &record.output]
        .into_iter()
        .find(|text| !text.trim().is_empty());
    if let Some(wrote) = wrote {
        notice.push_str("\n\nIt wrote:\n");
        let mut output = wrote.clone();
        super::mask_and_shorten(&mut output, secrets, NOTICE_EXCERPT_CHARS);
        notice.push_str(&output);
    }
    if comes_again {
        notice.push_str(
            "\n\nIt will be tried again at the schedule's next time. If it goes on failing you \
             will not be sent another message until it has worked again.",
        );
    }
    notice
}

#[cfg(test)]
pub(super) mod tests;
