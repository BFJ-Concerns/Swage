//! Schedules: durable definitions of recurring or one-off agent work.
//!
//! A schedule carries when to run (spec), what to ask (message), which
//! agent runs it and in what kind of session (session policy), where the
//! output goes (routing), and optionally what runs before the agent wakes: a
//! script, which wakes it only when there is something to do or is the whole
//! job by itself, and a cheap-model gate that can decide "no work needed".

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::delivery::{DeliveryRoutingRequest, DeliveryTarget};
use super::question::QuestionSubject;

/// When a schedule fires.
///
/// - `one_shot` — a single moment. `at` is an RFC 3339 instant, a date and
///   time with no offset, which is read in `time_zone`, or
///   `"in N seconds|minutes|hours|days"` from when it is saved. A schedule is
///   returned with the instant it came to.
/// - `interval` — natural-language `"every N seconds|minutes|hours|days"`.
/// - `cron` — a cron expression (seconds-resolution, as parsed by the
///   `cron` crate), read in `time_zone`.
///
/// `time_zone` is a zone's IANA name, such as `Europe/London`. Without one, a
/// time is UTC. `times` is how many runs the schedule's clock starts before
/// the schedule is completed; without it the schedule goes on for good.
///
/// A cron expression keeps to the clock of its zone as the clocks change. A
/// time the clocks pass over runs as soon as they have gone forward, and one
/// that comes twice runs the first time. An expression that covers every hour
/// of the day runs through each hour that passes instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum ScheduleSpec {
    OneShot {
        at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, as = "Option<_>")]
        time_zone: Option<String>,
    },
    Interval {
        every: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, as = "Option<_>")]
        times: Option<u32>,
    },
    Cron {
        cron: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, as = "Option<_>")]
        time_zone: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, as = "Option<_>")]
        times: Option<u32>,
    },
}

/// The time zone the person is in, as their browser gives it. A time an agent
/// puts in a schedule without naming a zone is read in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct PersonTimeZone {
    /// The zone's IANA name, such as `Europe/London`.
    pub time_zone: String,
}

/// Which session each run executes in.
///
/// - `fresh` — every run creates a new session in the selected topic, or
///   the general scope when `topic_id` is absent, for
///   `agent_id`, with a deliberately assembled opening context (the
///   schedule's message plus the previous run's outcome).
/// - `continuation` — every run continues the named session, executing as
///   whatever agent that session has at run time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "policy", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum SessionPolicy {
    Fresh {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, as = "Option<_>")]
        topic_id: Option<Uuid>,
        agent_id: String,
    },
    Continuation {
        session_id: Uuid,
    },
}

/// Who created a schedule.
///
/// This is provenance, not a request field: the surface that creates the
/// schedule stamps it (the settings UI and HTTP surface stamp `user`; the
/// scheduling tools stamp `agent`), so an agent cannot claim a schedule was
/// a person's. It answers the audit question "where did this schedule come
/// from" wherever schedules are listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum ScheduleCreator {
    /// A person, through the settings automation panel or the HTTP surface.
    User,
    /// An agent, through the scheduling tools. Carries the id of the agent
    /// that made it.
    Agent { agent_id: String },
}

/// A cheap-model check that runs before the main model wakes.
///
/// The gate model inspects the schedule's message, the optional criteria,
/// and the previous run's outcome, then verdicts `run` or `skip`. Its
/// decision and reasoning are recorded on the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct GateConfig {
    /// Model id or alias from the configured model catalogue.
    pub model: String,
    /// What "work needed" means for this schedule. When absent the gate
    /// judges from the schedule message and previous outcome alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub criteria: Option<String>,
    /// State the gate is shown before it decides, beyond the schedule's own
    /// record: what the criteria name. Declared here so a criterion about a
    /// file is decidable against that file, and refused at declaration when
    /// the schedule's session has nowhere to read it from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub observations: Vec<GateObservation>,
}

/// One thing a gate observes before deciding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum GateObservation {
    /// A file under the scheduled session's trusted workspace, by a path
    /// relative to it: the gate sees whether it exists, its size, and its
    /// opening excerpt.
    File { path: String },
}

/// A flag raised when a gate is declared: something about the declaration
/// the operator should know before the first fire. Derived from the gate as
/// stored, never persisted, so every surface that shows the schedule shows
/// the same flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum GateWarning {
    /// Criteria were declared but nothing is observed, so a criterion about
    /// a file or other workspace state can never be decided against that
    /// state: the gate skips such a criterion and names what it did not
    /// observe, rather than guessing at every fire.
    UnobservedCriteria { message: String },
}

/// How an update touches a schedule's gate.
///
/// A gate is an optional field, and clearing an optional field over the
/// wire needs a value distinct from "leave unchanged". So the gate slot on
/// an update is itself optional: absent leaves the gate as it stands, while
/// a present value is one of these two actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum ScheduleGateUpdate {
    /// Install this gate, replacing any existing one.
    Set(GateConfig),
    /// Remove the gate entirely.
    Clear,
}

/// The longest a schedule's script may be given to run, in seconds.
pub const MAX_SCRIPT_TIMEOUT_SECS: u64 = 3600;

/// A script a schedule runs before anything else, with no model involved.
///
/// It runs as a command of the schedule's own agent would: in the folder,
/// under the permissions and in the sandbox that agent's shell has. A script
/// that does not end with exit status 0 fails its run and wakes nobody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ScheduleScript {
    /// The script, as `sh` reads it.
    pub command: String,
    /// What a script that ends well leads to.
    pub then: ScriptFollowUp,
    /// How long the script may run, in seconds. Absent, it has as long as
    /// its agent's shell commands have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number | null")]
    pub timeout_secs: Option<u64>,
    /// What the script needs that its agent does not have, each thing by its
    /// name, such as `folder:/srv/notes`. A script has no model behind it to
    /// name what it lacks, so it is named here once, and each run asks for it
    /// before the script starts. A run that cannot have one of them fails
    /// with none of the script run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub needs: Vec<String>,
}

/// What a schedule does once its script has ended well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScriptFollowUp {
    /// Continue to the check, if any, then wake the agent with the output
    /// if the check allows it. A final `{"wakeAgent": false}` skips both.
    WakeAgent,
    /// The script is the whole job: what it wrote is delivered as it stands
    /// and no model runs. A script that wrote nothing delivers nothing, and
    /// neither does one that ends with the line that says there is nothing
    /// to do.
    DeliverOutput,
}

/// How an update touches a schedule's script. Absent on an update leaves
/// the script as it stands, as with [`ScheduleGateUpdate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum ScheduleScriptUpdate {
    /// Install this script, replacing any existing one.
    Set(ScheduleScript),
    /// Remove the script entirely.
    Clear,
}

/// What a schedule's script came to on one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScriptResult {
    /// It said there was nothing to do, so no agent was woken.
    NothingToDo,
    /// It finished successfully. A subsequent check can still skip the agent turn.
    WakeAgent,
    /// It ended well and was the whole job.
    Done,
    /// It ended badly, ran out of time, or could not be run.
    Failed,
    /// It was stopped before it ended: by a person or an agent, by the
    /// gateway stopping, or because what it belonged to was deleted or
    /// changed under it.
    Stopped,
}

/// A schedule's script as one run of the schedule ran it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ScriptRun {
    /// The script as it stood when it ran.
    pub script: ScheduleScript,
    pub started_at: DateTime<Utc>,
    /// Absent while the script runs. Where the gateway went down without
    /// ending the script, this is when it was next started.
    pub ended_at: Option<DateTime<Utc>>,
    /// Absent exactly where `ended_at` is.
    pub result: Option<ScriptResult>,
    /// Absent where the script did not end by itself.
    pub exit_code: Option<i32>,
    /// What it wrote to standard output.
    pub output: String,
    /// What it wrote to standard error.
    pub errors: String,
    /// Why it counts as failed, where it does.
    pub problem: Option<String>,
}

/// Lifecycle status of a schedule definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleStatus {
    Active,
    Paused,
    /// A one-shot that has fired, or an interval/cron that has made the runs
    /// it was given or has no next occurrence.
    Completed,
}

/// What caused a run to be created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleRunTrigger {
    /// The scheduler's clock reached the schedule's next occurrence.
    Tick,
    /// An operator fired the schedule by hand.
    Manual,
    /// An agent fired the schedule outside its timing.
    Agent,
}

/// Lifecycle state of a recorded run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleRunState {
    Pending,
    Running,
    Completed,
    /// Completed successfully but produced no assistant text.
    CompletedEmpty,
    Failed,
    /// Ended because its script was stopped before it finished, which is no
    /// failure — see the run's `error_message` for who or what stopped it.
    Stopped,
    /// Deliberately not executed — see the run's `skip_reason`.
    Skipped,
}

impl ScheduleRunState {
    /// Whether a run in this state has ended.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }
}

/// How far sending something to a destination has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunDeliveryStatus {
    /// Its turn has not come. A run that has ended sends it only when asked.
    Waiting,
    Sending,
    Sent,
    /// The destination may have received it: no answer came, or Swage
    /// stopped before one did. It is sent again only on request.
    Uncertain,
    /// The destination takes deliveries and sends none, as the development
    /// channels do.
    NotSent,
    Failed,
}

/// What became of a run's output, or of word that the run went wrong, at one
/// destination: the latest attempt to send it there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RunDelivery {
    /// The destination's place in the order the run sends in, which names it
    /// when the run is sent again to it alone.
    pub position: u32,
    pub target: DeliveryTarget,
    pub status: RunDeliveryStatus,
    /// Why it was not sent, or why nobody can know, where that is so.
    pub problem: Option<String>,
    /// Whether the first part of a long message arrived and the rest has
    /// not. Sending it again goes on from there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub partly_received: bool,
    /// Whether sending the run again, with no destination named, sends it
    /// here. Destinations that may have the message go together once no
    /// destination is known to lack it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub next_to_send: bool,
    pub at: DateTime<Utc>,
}

/// Which of a run's destinations to send its output to again.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct SendRunAgainRequest {
    /// The one destination, by its delivery's `position`, whatever else is
    /// outstanding. With none named, it goes to each marked `next_to_send`.
    #[serde(default)]
    pub destination: Option<u32>,
    /// The deliveries the person saw selected, in run order. Where given,
    /// send nothing if the selection or any of those attempts has changed.
    #[serde(default)]
    pub expected: Option<Vec<ExpectedDelivery>>,
}

/// The destination and latest attempt shown before sending again.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct ExpectedDelivery {
    pub position: u32,
    pub at: DateTime<Utc>,
}

/// The latest run of a schedule to have sent anything, where some of it did
/// not arrive or may not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct UndeliveredRun {
    pub run_id: Uuid,
    /// The destinations it did not reach.
    pub deliveries: Vec<RunDelivery>,
}

/// Why a run was skipped rather than executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The gate model decided no work was needed.
    Gate,
    /// The schedule's script said there was nothing to do.
    Script,
    /// A previous run of this schedule (or another turn in the target
    /// session) was still executing when this run came due.
    Overlap,
}

/// The gate model's recorded verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    Run,
    Skip,
}

/// A gate decision as recorded on a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct GateDecision {
    pub model: String,
    pub verdict: GateVerdict,
    pub reasoning: String,
}

/// String round-trips for the enums stored as TEXT columns or shown in
/// UIs. The strings match the serde snake_case wire names, so a value
/// reads identically in the database, on the wire, and on screen.
macro_rules! string_round_trip {
    ($ty:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        impl std::fmt::Display for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let s = match self {
                    $($ty::$variant => $text,)+
                };
                write!(f, "{s}")
            }
        }

        impl std::str::FromStr for $ty {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($text => Ok($ty::$variant),)+
                    other => Err(format!(
                        concat!("unknown ", stringify!($ty), ": {}"),
                        other
                    )),
                }
            }
        }
    };
}

string_round_trip!(ScheduleStatus {
    Active => "active",
    Paused => "paused",
    Completed => "completed",
});

string_round_trip!(ScheduleRunTrigger {
    Tick => "tick",
    Manual => "manual",
    Agent => "agent",
});

string_round_trip!(ScheduleRunState {
    Pending => "pending",
    Running => "running",
    Completed => "completed",
    CompletedEmpty => "completed_empty",
    Failed => "failed",
    Stopped => "stopped",
    Skipped => "skipped",
});

string_round_trip!(RunDeliveryStatus {
    Waiting => "waiting",
    Sending => "sending",
    Sent => "sent",
    Uncertain => "uncertain",
    NotSent => "not_sent",
    Failed => "failed",
});

string_round_trip!(SkipReason {
    Gate => "gate",
    Script => "script",
    Overlap => "overlap",
});

string_round_trip!(GateVerdict {
    Run => "run",
    Skip => "skip",
});

/// Create a schedule.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct CreateScheduleRequest {
    /// What each run asks the agent to do.
    pub message: String,
    pub spec: ScheduleSpec,
    pub session: SessionPolicy,
    /// Defaults to local-record-only routing when omitted.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub routing: Option<DeliveryRoutingRequest>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub gate: Option<GateConfig>,
    /// A script to run before the agent wakes, or in its place.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub script: Option<ScheduleScript>,
}

/// Partially update a schedule.
///
/// The session policy is fixed at creation — delete and recreate to change
/// where runs execute.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct UpdateScheduleRequest {
    /// Refuse the edit if the schedule changed since the caller read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub expected_updated_at: Option<DateTime<Utc>>,
    /// Recognised so an attempted agent change receives an actionable refusal.
    /// The agent is fixed when the schedule is created.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub agent_id: Option<String>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub message: Option<String>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub spec: Option<ScheduleSpec>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub routing: Option<DeliveryRoutingRequest>,
    /// When replacing routing, refuse the edit if the destinations changed
    /// since the caller read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub expected_routing: Option<DeliveryRoutingRequest>,
    /// Set or clear the gate. Absent leaves the existing gate untouched.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub gate: Option<ScheduleGateUpdate>,
    /// Set or clear the script. Absent leaves the existing script untouched.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub script: Option<ScheduleScriptUpdate>,
}

/// A schedule as returned by the API.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct Schedule {
    pub id: Uuid,
    pub message: String,
    pub status: ScheduleStatus,
    pub spec: ScheduleSpec,
    pub session: SessionPolicy,
    /// Where this schedule came from — a person or an agent.
    pub creator: ScheduleCreator,
    /// The agent's name in the conversation that made the schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_display_name: Option<String>,
    pub routing: DeliveryRoutingRequest,
    pub gate: Option<GateConfig>,
    /// Declaration-time flags on the gate, derived from it as stored; empty
    /// when there is no gate or nothing to flag.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub gate_warnings: Vec<GateWarning>,
    /// What the person has allowed every run of it. A change to its
    /// instructions takes nothing from this.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub allowed: Vec<QuestionSubject>,
    pub script: Option<ScheduleScript>,
    /// The latest run of this schedule's script: when it ran, whether it
    /// failed, and the opening of what it wrote. A running script stays visible
    /// even after removal. The run keeps the whole output.
    pub last_script_run: Option<ScriptRun>,
    /// Whether the agent this schedule runs as no longer exists, so that no
    /// run of it can start, including a repeat of a finished one-off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub agent_missing: bool,
    /// Failed deliveries to current destinations on the latest run that tried to send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undelivered: Option<UndeliveredRun>,
    /// How many of the runs the timing's `times` gives it are still to start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times_left: Option<u32>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A recorded run: everything needed to reconstruct what happened.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ScheduleRun {
    pub id: Uuid,
    pub schedule_id: Uuid,
    pub trigger: ScheduleRunTrigger,
    pub state: ScheduleRunState,
    pub skip_reason: Option<SkipReason>,
    /// When the occurrence was due, which can be well before the run began
    /// where Swage was not running then. Absent for a run started outside the
    /// schedule's timing.
    pub scheduled_for: Option<DateTime<Utc>>,
    /// The session the run executed in — created fresh or continued,
    /// depending on the schedule's session policy. Absent when the run
    /// never reached a session (gated out, skipped for overlap, or settled
    /// by the schedule's script).
    pub session_id: Option<Uuid>,
    /// Whether that session has since been deleted, so that `session_id`
    /// names nothing that can be opened.
    pub session_deleted: bool,
    pub turn_id: Option<Uuid>,
    pub gate: Option<GateDecision>,
    pub script: Option<ScriptRun>,
    pub output_text: Option<String>,
    pub error_message: Option<String>,
    /// Where the run's output, or word that it went wrong, was sent and
    /// whether it arrived. Empty where the run sent nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub deliveries: Vec<RunDelivery>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ScheduleListResponse {
    pub schedules: Vec<Schedule>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ScheduleRunListResponse {
    pub runs: Vec<ScheduleRun>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TriggerScheduleResponse {
    pub run: ScheduleRun,
}
