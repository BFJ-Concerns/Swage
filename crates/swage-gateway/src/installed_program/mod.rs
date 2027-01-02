//! Turns run by a maker's own program installed on this machine, on the
//! subscription the person signed in to it with.
//!
//! Each turn is one piece of work for the program's own agent, start to
//! finish. The program is run as installed and keeps its own sign-in, which
//! nothing here reads: it is asked whether someone is signed in
//! ([`account`]) and nothing more. What it is given is the session's
//! instructions, the person's words, and a way to call the session's tools
//! ([`link`]), and whatever it does passes through the turn
//! ([`requests`]), so grants, questions, the sandbox and the record are
//! those of any other turn.
//!
//! The parts, by what they know:
//!
//! - This module runs the turn and knows no program.
//! - [`program`] says what a turn asks of a program, and [`claude`],
//!   [`antigravity`] and [`codex`] each speak one program's protocol.
//! - [`process`] starts a program for the length of one prompt and passes its
//!   messages. Codex serves every turn from one process of its own, which
//!   the `swage_codex` crate keeps.

pub(crate) mod account;
mod antigravity;
mod claude;
pub(crate) mod codex;
mod inputs;
mod link;
pub(crate) mod process;
pub(crate) mod program;
mod reach;
mod request;
mod requests;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};
use swage_agent::context::TurnExecutionContext;
use swage_agent::event::SchemaValidationError;
use swage_agent::extraction::extract_json_values;
use swage_agent::model_call::{ModelCallSteps, ModelReply, ReplyCalls};
use swage_agent::request_input::{InputOffer, InputOrigin, InputReceipt, ReceivedBy};
use swage_agent::schema_contract::{output_correction, output_requirements};
use swage_agent::{AgentError, AgentEvent, HostedTurn, OutboundMessage, ProviderRoundOutcome};
use swage_core::{ChatMessage, EffortControl, FinishReason, ProviderError, ResolvedEffort, Role};
use swage_protocol::client::context::{ProviderAttemptOutcome, ProviderAttemptRecord};
use swage_protocol::client::runtime_settings::CachedInput;
use swage_protocol::client::turn::TurnServingModel;
use swage_storage::model::{
    AppendMessage, NewAuditEvent, ProgramConversation, ThreadState, TurnEnding, TurnState,
};
use swage_storage::store::Storage;
use swage_tool::dispatch::ToolDispatcher;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use self::process::Launcher;
use self::program::{CallUsage, Failure, Heard, Program, Task, Worker};
use self::request::Conversation;
use self::requests::TakenUp;
use crate::completion_record::turn_cost::{self, Part};
use crate::state::AppState;

/// How a request handed to a program is named among a turn's attempts, where
/// another turn's names its place in a chain of providers. The program sends
/// what it sends to the model itself, past everything the gateway puts
/// around its own provider calls.
pub(crate) const ATTEMPT_ROUTE: &str = "installed-program";

/// A turn for a maker's program to run.
pub(crate) struct ProgramTurn {
    /// The turn the program works for: its tools, questions, reply and
    /// record.
    pub(crate) turn: HostedTurn,
    /// What the session's commands may reach on this machine, or none where
    /// they run on another.
    pub(crate) reach: Option<Arc<dyn crate::turn::GrantedReach>>,
    pub(crate) program: Program,
    /// The program as it is started: its name on the gateway's path, or a
    /// path to it.
    pub(crate) command: String,
    pub(crate) launcher: Arc<dyn Launcher>,
    /// Whether the person said the program may work on whatever it is set up
    /// with, and not on their plan alone.
    pub(crate) on_own_setup: bool,
    pub(crate) model: String,
    pub(crate) provider_id: String,
    pub(crate) effort: Option<ResolvedEffort>,
    pub(crate) user_message: String,
    /// The steps served around the model call: before it once, over the
    /// context the program is handed, and after each completed round, whose
    /// text is held while any step is served there.
    pub(crate) model_call_steps: Option<Arc<dyn ModelCallSteps>>,
    pub(crate) step_failures: Option<Arc<crate::turn_graph::steps::StepFailurePolicy>>,
    /// How the turn's failure is worded where it is recorded.
    pub(crate) failure_wording: crate::turn::TurnFailureWording,
}

impl ProgramTurn {
    fn turn_id(&self) -> Uuid {
        self.turn.execution().turn_id
    }

    fn thread_id(&self) -> Uuid {
        self.turn.execution().thread_id
    }

    fn required_step_error(&self) -> Result<(), AgentError> {
        match self
            .step_failures
            .as_deref()
            .and_then(crate::turn_graph::steps::StepFailurePolicy::stopped)
        {
            Some(reason) => Err(AgentError::RequiredStepFailed(reason.to_owned())),
            None => Ok(()),
        }
    }

    /// Whether steps rewrite a round's text once it is whole.
    fn serves_after(&self) -> bool {
        self.model_call_steps
            .as_ref()
            .is_some_and(|steps| steps.serves_after())
    }

    /// `failure` in words for the person, and as the turn's error.
    fn failed(&self, failure: Failure) -> (String, AgentError) {
        let name = self.program.name();
        let sign_in = || account::how_to_sign_in(self.program, &self.command);
        let words = match failure {
            Failure::NotStarted(why) => format!(
                "{name} could not be started on the computer Swage runs on: {why}. Check that it is installed there"
            ),
            Failure::NotReady(why) => {
                format!("Swage could not set {name} up for this turn: {why}")
            }
            Failure::SignedOut => format!(
                "{name} is not signed in on the computer Swage runs on. {}, then send the message again",
                sign_in()
            ),
            Failure::NotOnPlan(how) => {
                let own = self.program.may_use_own_setup();
                let started_by_another = if own && self.command != self.program.default_command() {
                    format!(
                        ". If `{}` is what sets that up, empty Command for this provider in Settings, under Providers, and Swage starts {name} itself",
                        self.command
                    )
                } else {
                    String::new()
                };
                let otherwise = if own {
                    format!(
                        ". To run turns on '{how}' instead, say so for this provider in Settings, under Providers"
                    )
                } else {
                    String::new()
                };
                format!(
                    "{name}, on the computer Swage runs on, would run this turn on '{how}' and not on your {plan}, so it was not run. {} with your {plan}, then send the message again{started_by_another}{otherwise}",
                    sign_in(),
                    plan = self.program.plan(),
                )
            }
            Failure::Failed(why) => format!("{name} did not finish the turn: {why}"),
        };
        // Whoever the program calls can repeat the key it was handed.
        let words = self.turn.safe_reply(&words);
        let error = AgentError::ProviderFailed(ProviderError::InvalidResponse(words.clone()));
        (words, error)
    }

    /// What a conversation the program kept has to match for this turn to
    /// go on with it: where it was held, and how `worker` opens one.
    ///
    /// The two are compared whole, so whatever is added here is left out where
    /// it says nothing: a conversation noted before there was such a thing to
    /// say is then the same as one noted since, and goes on after an upgrade.
    fn setup(&self, worker: &dyn Worker) -> Value {
        let config = self.turn.config();
        let mut setup = json!({
            "provider": self.provider_id,
            "program": self.program.name(),
            "command": self.command,
            "directory": config.working_directory,
            "roots": config.allowed_paths,
        });
        if self.on_own_setup {
            setup["on_own_setup"] = true.into();
        }
        let opened_with = worker.opens_with();
        if !opened_with.is_null() {
            setup["opened_with"] = opened_with;
        }
        setup
    }

    /// Have the program stop what of the turn still goes on. The turn has
    /// ended, so what was done meanwhile is in its record alone.
    async fn leave(&self, state: &AppState, worker: &dyn Worker) {
        let (told, mut late) = mpsc::unbounded_channel();
        let recording = async {
            let mut calls = CallsOf::the(self);
            while let Some(heard) = late.recv().await {
                let heard = calls.keep(state, heard).await;
                let Some((kind, item)) = heard.and_then(kept_as) else {
                    continue;
                };
                if let Err(error) = note(state, self, &kind, item).await {
                    tracing::warn!(%error, "failed to record what a program did as its turn ended");
                }
            }
        };
        tokio::join!(worker.leave(told), recording);
    }

    /// The program's own conversation that holds this thread as it stands:
    /// one that served its last turn. Where another model answered since, or
    /// a turn ended short, what the program kept is not what was said.
    async fn kept_conversation(
        &self,
        storage: &dyn Storage,
        worker: &dyn Worker,
    ) -> Result<Option<ProgramConversation>, AgentError> {
        // Without the session's files here the program works in a folder of
        // the turn's own, and one that goes by the folder finds what it kept
        // there no more.
        if self.reach.is_none() && worker.keeps_by_folder() {
            return Ok(None);
        }
        let Some(kept) = storage.get_program_conversation(self.thread_id()).await? else {
            return Ok(None);
        };
        let turns = storage
            .list_turn_ids_in_written_order(self.thread_id())
            .await?;
        let last = turns
            .iter()
            .position(|id| *id == self.turn_id())
            .and_then(|at| at.checked_sub(1))
            .map(|at| turns[at]);
        let holds_it = last == Some(kept.last_turn_id)
            && serde_json::from_str(&kept.setup).ok() == Some(self.setup(worker))
            && worker.still_has(&kept.id).await;
        Ok(holds_it.then_some(kept))
    }
}

/// The turn's context as a program is handed it.
#[derive(Debug, PartialEq)]
struct Handed {
    instructions: String,
    prompt: String,
    images: Vec<String>,
}

impl Handed {
    fn images(context: &Conversation) -> Vec<String> {
        context
            .asked()
            .flat_map(ChatMessage::content)
            .filter_map(|part| match part {
                swage_core::ContentPart::ImageUrl { url } => Some(url.clone()),
                swage_core::ContentPart::Text { .. } => None,
            })
            .collect()
    }

    /// Everything, for a program that knows nothing of the conversation.
    fn whole(context: &Conversation) -> Self {
        let asked: Vec<_> = context.asked().map(ChatMessage::text_content).collect();
        Self {
            instructions: instructions(context.messages(), &context.said_before()),
            images: Self::images(context),
            prompt: asked.join("\n\n"),
        }
    }

    /// What is new to a program that holds the conversation up to its last
    /// reply, all but what was `said_before` it began.
    fn since_last_reply(context: &Conversation, said_before: &str) -> Self {
        let images = Self::images(context);
        let context = context.messages();
        let since = context
            .iter()
            .rposition(|message| message.role() == Role::Assistant)
            .map_or(0, |at| at + 1);
        Self {
            instructions: instructions(context, said_before),
            images,
            prompt: texts_by(Role::User, &context[since..]).join("\n\n"),
        }
    }
}

fn texts_by(role: Role, messages: &[ChatMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.role() == role)
        .map(ChatMessage::text_content)
        .collect()
}

/// The session's instructions with what was `said_before` the program's own
/// conversation. They replace those of the turn before, so they carry it on
/// every turn.
fn instructions(context: &[ChatMessage], said_before: &str) -> String {
    let mut parts = texts_by(Role::System, context);
    if !said_before.is_empty() {
        parts.push(said_before.to_owned());
    }
    parts.join("\n\n")
}

/// The reply as far as it has got.
struct ReplySoFar<'a> {
    turn: &'a HostedTurn,
    /// The round it is in, from 1.
    round: usize,
    /// The safe text of attempts whose shape was refused. A turn that ends
    /// without an accepted reply keeps it; a completed one shows only the
    /// accepted attempt.
    refused: String,
    /// The current attempt's text as the program sent it.
    current: String,
    /// The program's message `current` ends in.
    message: String,
    /// Whether steps have yet to rewrite `current`, which until then is not
    /// the person's to see. Any other text is shown as it arrives.
    awaits_steps: bool,
    /// Whether the whole reply is on the record already.
    recorded: bool,
}

impl ReplySoFar<'_> {
    /// Add the next piece of the program's message `message`, each message
    /// a paragraph of its own.
    fn push(&mut self, message: String, text: &str) {
        if message != self.message {
            self.message = message;
            if !self.current.is_empty() {
                self.add("\n\n");
            }
        }
        self.add(text);
    }

    fn add(&mut self, text: &str) {
        self.current.push_str(text);
        if !self.awaits_steps {
            self.turn.show(text);
        }
    }

    /// Take `text` for the current attempt's, as the steps after it left it.
    fn settle(&mut self, text: String) {
        self.current = text;
        self.awaits_steps = false;
        self.turn.show(&self.current);
    }

    /// Give up on the current attempt, keeping its text.
    fn refuse_attempt(&mut self, safe: &str) {
        self.refused.push_str(safe);
        self.current.clear();
        self.message.clear();
    }

    /// What a turn ending here keeps of the reply.
    fn kept(&self) -> Option<String> {
        if self.recorded {
            return None;
        }
        let mut kept = self.refused.clone();
        if !self.awaits_steps {
            kept.push_str(&self.turn.safe_reply(&self.current));
        }
        Some(kept)
    }
}

/// Run the turn in its program. A turn that ends short of its reply is ended
/// here and nowhere else, whatever ended it: its ending, the reply it had
/// reached and the calls it was making go into the record in one write.
pub(crate) async fn run_turn(
    state: AppState,
    request: ProgramTurn,
) -> Result<OutboundMessage, AgentError> {
    let turn = &request.turn;
    let mut reply = ReplySoFar {
        turn,
        round: 0,
        refused: String::new(),
        current: String::new(),
        message: String::new(),
        awaits_steps: request.serves_after(),
        recorded: false,
    };
    // How the turn's views are told of a failure, where the error itself
    // does not word it for them.
    let mut told = None;
    let mut worker = None;
    let ran = Box::pin(run_model(
        &state,
        &request,
        &mut worker,
        &mut reply,
        &mut told,
    ))
    .await;
    let error = match ran {
        Ok(sent) => {
            if let Some(worker) = &worker {
                request.leave(&state, worker.as_ref()).await;
            }
            return Ok(sent);
        }
        Err(error) => error,
    };
    turn.stop();
    // What was cut off is in the turn's record before its ending settles it.
    if let Some(worker) = &worker {
        let mut calls = CallsOf::the(&request);
        for heard in worker.rest().await {
            let recorded = record_work(&state, &request, &mut calls, reply.round, heard);
            if let Err(error) = recorded.await {
                tracing::warn!(%error, "failed to record what a program did as its turn ended");
            }
        }
    }
    let shut_down = || {
        let reason = state.turn_interruption.get().cloned();
        TurnEnding::ShutDown(
            reason.unwrap_or_else(|| crate::shutdown::TURN_SHUTDOWN_REASON.to_owned()),
        )
    };
    let ownership = state.turn_ownership.session(turn.execution().session_id);
    let mut failed = None;
    let ending = match &error {
        AgentError::Cancelled => {
            // A shutdown settles the ending of each turn before it says why,
            // so the ending is asked for and not told from the reason alone.
            let proposed = match state.turn_interruption.get() {
                Some(_) => TurnState::Interrupted,
                None => TurnState::Cancelled,
            };
            match ownership.conclude(request.turn_id(), proposed).await {
                TurnState::Interrupted => shut_down(),
                // It asked for the restart that stops it.
                TurnState::Completed => TurnEnding::Completed,
                _ => TurnEnding::Cancelled,
            }
        }
        AgentError::ApprovalTimedOut | AgentError::ToolQuestionTimedOut { .. } => {
            // The program has just been waited on to stop, and a Stop can
            // have been accepted meanwhile.
            match ownership
                .conclude(request.turn_id(), TurnState::Interrupted)
                .await
            {
                TurnState::Cancelled => TurnEnding::Cancelled,
                _ => TurnEnding::Interrupted(error.to_string()),
            }
        }
        _ => {
            let event = told.unwrap_or_else(|| AgentEvent::Error {
                message: error.to_string(),
                provider_failure: matches!(error, AgentError::ProviderFailed(_)),
            });
            let explanation =
                swage_agent::FailureExplanation::explain(&request.failure_wording, &event)
                    .unwrap_or_else(|| error.to_string());
            failed = Some(event);
            // Seal the turn's ending before writing it so an acknowledged
            // Stop keeps its cancellation and a failure is published only
            // after it lands durably.
            match ownership
                .conclude_failure(request.turn_id(), &explanation)
                .await
            {
                TurnState::Cancelled => TurnEnding::Cancelled,
                TurnState::Interrupted => shut_down(),
                _ => TurnEnding::Failed(explanation),
            }
        }
    };
    let ended = turn.end_short(reply.kept().as_deref(), ending).await;
    if let Some(failed) = failed.filter(|_| ended == Some(TurnState::Failed)) {
        turn.send(failed);
    }
    // The ending is written before the program's answer to being stopped is
    // waited on, which a shutdown does not do.
    if let Some(worker) = &worker {
        request.leave(&state, worker.as_ref()).await;
    }
    // A Stop that came before the failure is what the turn's views are told.
    Err(if ended == Some(TurnState::Cancelled) {
        AgentError::Cancelled
    } else {
        error
    })
}

async fn run_model<'a>(
    state: &'a AppState,
    request: &'a ProgramTurn,
    worker: &mut Option<Box<dyn Worker + 'a>>,
    reply: &mut ReplySoFar<'_>,
    told: &mut Option<AgentEvent>,
) -> Result<OutboundMessage, AgentError> {
    let turn = &request.turn;
    let turn_id = request.turn_id();
    let storage = &state.storage;
    storage
        .update_turn_state(turn_id, TurnState::Processing)
        .await?;
    storage
        .update_state(request.thread_id(), ThreadState::Processing)
        .await?;
    turn.send(AgentEvent::TurnStarted { turn_id });

    // The program is handed the turn's context once and makes its own model
    // calls inside it: the steps before the model call see that context
    // once, as round 1.
    let given = Conversation::asking(turn.context().to_vec(), &request.user_message);
    let (context, history_changed) = match request.model_call_steps.as_ref() {
        Some(steps) => {
            let returned = tokio::select! {
                biased;
                () = turn.stopped() => return Err(AgentError::Cancelled),
                returned = steps.before(1, given.messages().to_vec()) => returned,
            };
            let context = given.as_returned(returned);
            // A program that goes on with its own conversation holds what was
            // said before as it was said, and goes by it until it is
            // corrected. Where a step changed either, the turn starts over
            // with one that is handed all of it, and so does the turn after.
            let changed =
                context.said_before() != given.said_before() || !context.corrects_as(&given);
            (context, changed)
        }
        None => (given, false),
    };
    request.required_step_error()?;
    // The steps' word on the request is the last one: what they took out is
    // not put back.
    if context.asked().flat_map(ChatMessage::content).all(
        |part| matches!(part, swage_core::ContentPart::Text { text } if text.trim().is_empty()),
    ) {
        return Err(AgentError::InvalidConfig(
            "a step before the model call left nothing for the model to answer".to_owned(),
        ));
    }
    // The program may have to be started to answer for either of what follows,
    // which a Stop does not wait for.
    let made = tokio::select! {
        biased;
        () = turn.stopped() => return Err(AgentError::Cancelled),
        made = request.program.worker(state, request) => made?,
    };
    let worker: &dyn Worker = &**worker.insert(made);

    let config = turn.config();
    let requirements = config.output_schema.as_ref().map(output_requirements);
    let validator = config
        .output_schema
        .as_ref()
        .map(swage_core::json_schema_validator)
        .transpose()
        .map_err(|error| AgentError::InvalidConfig(format!("invalid output schema: {error}")))?;
    let with_requirements = |mut handed: Handed| {
        if let Some(requirements) = &requirements {
            handed.instructions.push_str("\n\n");
            handed.instructions.push_str(requirements);
        }
        handed
    };
    let whole = || with_requirements(Handed::whole(&context));

    let kept = if history_changed {
        None
    } else {
        tokio::select! {
            biased;
            () = turn.stopped() => return Err(AgentError::Cancelled),
            kept = request.kept_conversation(storage.as_ref(), worker) => kept?,
        }
    };
    let (mut handed, mut conversation, mut before) = match kept {
        Some(kept) => {
            let new = Handed::since_last_reply(&context, &kept.said_before);
            (with_requirements(new), Some(kept.id), kept.said_before)
        }
        None => (whole(), None, context.said_before()),
    };
    let mut work = Work {
        state,
        request,
        worker,
        has_unconfirmed_input: false,
        undecided: None,
        sent: HashSet::new(),
        place: Place::of(request)?,
        calls: 0,
        own_calls: HashSet::new(),
        usage: Some((0, 0)),
        cached: CachedInput::default(),
    };
    let mut attempt = 0;
    let structured_output = loop {
        reply.awaits_steps = request.serves_after();
        reply.round += 1;
        let round = reply.round;
        let kept = conversation.is_some() && attempt == 0;
        let ended = work.round(round, &handed, &mut conversation, reply).await;
        match ended {
            Ok(()) => {}
            // The program may have lost or cleared the conversation it
            // kept. Nothing came of asking for it, so the turn starts over
            // with a new one.
            Err(Ended::Program { began: false, .. }) if kept => {
                conversation = None;
                before = context.said_before();
                handed = whole();
                continue;
            }
            Err(Ended::Program { failure, .. }) => {
                let (message, error) = request.failed(failure);
                *told = Some(AgentEvent::Error {
                    message,
                    provider_failure: true,
                });
                return Err(error);
            }
            Err(Ended::Turn(error)) => return Err(error),
        }
        request.required_step_error()?;
        if let Some(steps) = request
            .model_call_steps
            .as_ref()
            .filter(|steps| steps.serves_after())
        {
            // The round's calls ran inside it, so the reply reaches the steps
            // closed; the program's own conversation keeps the model's words.
            let whole = ModelReply {
                text: std::mem::take(&mut reply.current),
                tool_calls: Vec::new(),
                finish_reason: FinishReason::Stop,
            };
            tokio::select! {
                biased;
                () = turn.stopped() => return Err(AgentError::Cancelled),
                settled = steps.after(round, whole, ReplyCalls::Closed) => {
                    // A reply that a required step did not get to is not the
                    // person's to see.
                    request.required_step_error()?;
                    reply.settle(settled.text);
                }
            }
            work.reply_settled().await?;
        }

        let (Some(validator), Some(requirements)) = (&validator, &requirements) else {
            break None;
        };
        let found = extract_json_values(&reply.current);
        if let Some(value) = found.iter().rfind(|value| validator.is_valid(value)) {
            break Some(value.clone());
        }
        let errors = match found.last() {
            Some(value) => validator
                .iter_errors(value)
                .map(|error| SchemaValidationError {
                    // Both can quote the reply.
                    path: turn.safe_reply(&error.instance_path().to_string()),
                    message: turn.safe_reply(&error.to_string()),
                })
                .collect(),
            None => vec![SchemaValidationError {
                path: String::new(),
                message: "the reply holds no JSON value".into(),
            }],
        };
        let refused = turn.safe_reply(&reply.current);
        reply.refuse_attempt(&refused);
        attempt += 1;
        if attempt > config.max_output_retries {
            *told = Some(AgentEvent::OutputSchemaFailed {
                turn_id,
                attempts: attempt,
                errors,
            });
            return Err(AgentError::OutputSchemaFailed {
                attempts: attempt,
                final_reply: refused,
            });
        }
        // The request and every call already made stay in the program's
        // conversation, so only the correction goes to it: the request again
        // would repeat its side effects.
        handed.images.clear();
        handed.prompt = output_correction(&errors, requirements);
        turn.send(AgentEvent::OutputSchemaRetry {
            turn_id,
            attempt,
            max_retries: config.max_output_retries,
            errors,
        });
    };

    // Before the turn reads as completed: what is still going is stopped with
    // it.
    let mut calls = CallsOf::the(request);
    for heard in worker.rest().await {
        if let Heard::Began(call) | Heard::Did { call, .. } = &heard {
            work.own_calls.insert(call.id.clone());
        }
        record_work(state, request, &mut calls, reply.round, heard).await?;
    }
    let settled = turn.settle_own_calls().await;
    in_the_record(state, request, "tool_call", settled).await?;
    let tool_calls = work.tool_calls();
    let response = turn.safe_reply(&reply.current);
    storage.update_response(turn_id, &response).await?;
    storage
        .append_message(AppendMessage {
            client_id: None,
            thread_id: request.thread_id(),
            attachments: Vec::new(),
            turn_id: Some(turn_id),
            role: Role::Assistant,
            origin: swage_storage::MessageOrigin::Assistant,
            delivered: false,
            content: response.clone(),
            agent_id: config.agent_id.clone(),
        })
        .await?;
    reply.recorded = true;
    // The structured result is kept before the turn reads as completed.
    if let Some(structured) = structured_output.as_ref() {
        storage
            .update_structured_output(turn_id, structured)
            .await?;
    }
    // The answer is on the record before the turn is said to have completed,
    // so one whose answer could not be written is never recovered as a turn
    // that has. Whatever was waited for above, a Stop accepted meanwhile ends
    // the turn as stopped, with its whole reply. From here one is refused.
    let ending = state
        .turn_ownership
        .session(turn.execution().session_id)
        .conclude(turn_id, TurnState::Completed)
        .await;
    if turn.is_stopped() || ending != TurnState::Completed {
        return Err(AgentError::Cancelled);
    }
    // The program may remember a user item it never sent to its model.
    // The queue still owns that item. Rebuild from the recorded history
    // next time so it cannot also arrive through the resumed conversation.
    if let Some(id) = conversation.filter(|_| !history_changed && !work.has_unconfirmed_input) {
        let kept = ProgramConversation {
            id,
            setup: request.setup(worker).to_string(),
            last_turn_id: turn_id,
            said_before: before,
        };
        storage
            .set_program_conversation(request.thread_id(), Some(&kept))
            .await?;
    }
    storage
        .update_turn_state(turn_id, TurnState::Completed)
        .await?;
    storage
        .update_state(request.thread_id(), ThreadState::Idle)
        .await?;
    turn.send(AgentEvent::TurnCompleted {
        incomplete_reason: None,
        incomplete_account: None,
        turn_id,
        input_tokens: work.usage.map(|(input, _)| input),
        output_tokens: work.usage.map(|(_, output)| output),
        cached_input: work.cached,
        tool_calls_count: tool_calls,
        structured_output: structured_output.clone(),
    });
    let (input_tokens, output_tokens) = work.usage.unwrap_or_default();
    Ok(OutboundMessage {
        incomplete_reason: None,
        response,
        turn_id,
        input_tokens,
        output_tokens,
        tool_calls_count: tool_calls,
        structured_output,
    })
}

/// Why a round did not complete.
enum Ended {
    /// The program gave up; `began` says whether anything had come of the
    /// round by then.
    Program { failure: Failure, began: bool },
    /// The turn is ending.
    Turn(AgentError),
}

/// A finished round whose reply steps have yet to settle. Dropped with the
/// turn where it ends before they have: the turn keeps none of the reply, so
/// nothing shows what its model was handed to have been acted on.
struct Undecided<'a> {
    now: Round,
    attempt: Attempt<'a>,
    results: requests::Results,
}

/// The turn's work across the rounds of it.
struct Work<'a> {
    has_unconfirmed_input: bool,
    undecided: Option<Undecided<'a>>,
    /// A retry must not offer a message again, even while it is pending.
    sent: HashSet<Uuid>,
    state: &'a AppState,
    request: &'a ProgramTurn,
    worker: &'a dyn Worker,
    place: Place,
    /// How many calls the turn has made of the session's tools.
    calls: u32,
    /// What the program has done itself, by its own ids.
    own_calls: HashSet<String>,
    /// The tokens every model call took together; none once a round has
    /// passed that reported no use.
    usage: Option<(u32, u32)>,
    /// Of what those calls read, what the program reported its maker's
    /// prompt cache served and wrote.
    cached: CachedInput,
}

/// What a round has come to while its program works.
#[derive(Default)]
struct Round {
    number: usize,
    /// Each new message and the last complete call when the program took
    /// it. By the time the response ends, more calls may have finished.
    inputs: Vec<(InputOffer, Option<i32>)>,
    sent: HashSet<Uuid>,
    unconfirmed_inputs: usize,
    /// Whether the response now coming in has made a call.
    called: bool,
    /// Posts of a board that the model has, or may have, and has yet to say
    /// or do anything after. A turn cut off there leaves them waiting.
    unanswered: Vec<InputReceipt>,
    /// The model the program works on, by its last word.
    model: Option<TurnServingModel>,
    /// The last model anything has come of, which has served the turn.
    served: Option<TurnServingModel>,
    /// Whether anything of a model's has reached the turn.
    contributed: bool,
    /// Whether that was words of the reply that the turn keeps.
    replied: bool,
    reasoning: String,
    /// Whether anything has come of the round: the prompt taken up, words, an
    /// action, a finished call of the model or a call of a tool.
    began: bool,
    /// What the model calls took together, by those that said.
    usage: Option<CallUsage>,
    /// Whether a call was made that did not say what it took.
    unreported: bool,
    /// What the program did itself in it, by its own ids.
    own_calls: HashSet<String>,
}

/// The request a round hands the program, as the turn's record tells what
/// became of it.
struct Attempt<'a> {
    request: &'a ProgramTurn,
    record: ProviderAttemptRecord,
}

fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default()
}

impl<'a> Attempt<'a> {
    fn open(request: &'a ProgramTurn, round: usize, body: Value) -> Self {
        let attempt = Self {
            request,
            record: ProviderAttemptRecord {
                id: Uuid::new_v4().to_string(),
                round,
                attempt: 1,
                provider: request.program.name().to_owned(),
                provider_id: Some(request.provider_id.clone()),
                model_id: request.model.clone(),
                contributed_output: false,
                contributed_reply: false,
                reply_undecided: false,
                route_id: ATTEMPT_ROUTE.to_owned(),
                destination: None,
                request: Some(body),
                started_at_ms: now_ms(),
                ended_at_ms: None,
                outcome: ProviderAttemptOutcome::Outstanding,
                usage: None,
                error: None,
            },
        };
        attempt.tell();
        attempt
    }

    fn tell(&self) {
        self.request.turn.send(AgentEvent::ProviderAttempt {
            turn_id: self.request.turn_id(),
            record: self.record.clone(),
        });
    }

    /// Say in the request what the program works on, which only it knows.
    fn works_on(&mut self, what: String) {
        if let Some(body) = &mut self.record.request {
            body["works_on"] = what.into();
        }
        self.tell();
    }

    /// Where the reply is `undecided`, this is called again once the steps
    /// have settled it.
    fn settle(
        &mut self,
        now: &Round,
        outcome: &Result<(), Ended>,
        undecided: bool,
        results: &requests::Results,
    ) {
        let results = results.recorded();
        if !results.is_empty()
            && let Some(body) = &mut self.record.request
        {
            body["tool_results"] = Value::Array(results);
        }
        self.record.reply_undecided = undecided;
        self.record.ended_at_ms.get_or_insert_with(now_ms);
        self.record.contributed_output = now.contributed;
        self.record.contributed_reply = now.replied;
        if let Some(model) = &now.served {
            self.record.model_id.clone_from(&model.model_id);
        }
        self.record.usage = now.whole_usage().map(CallUsage::reported);
        (self.record.outcome, self.record.error) = match outcome {
            Ok(()) => (ProviderAttemptOutcome::Succeeded, None),
            Err(Ended::Program { failure, began }) => (
                // The program is asked who is signed in before it is handed
                // anything.
                if !began && !matches!(failure, Failure::Failed(_)) {
                    ProviderAttemptOutcome::NotSent
                } else {
                    ProviderAttemptOutcome::Failed
                },
                Some(self.request.failed(failure.clone()).0),
            ),
            Err(Ended::Turn(_)) => (ProviderAttemptOutcome::Interrupted, None),
        };
        self.tell();
    }
}

impl Work<'_> {
    /// The steps after the model call have settled the round's reply, so what
    /// its model was handed is behind something the turn keeps.
    async fn reply_settled(&mut self) -> Result<(), AgentError> {
        let Some(Undecided {
            mut now,
            mut attempt,
            results,
        }) = self.undecided.take()
        else {
            return Ok(());
        };
        now.completed(self.state, self.request, &results).await?;
        attempt.settle(&now, &Ok(()), false, &results);
        self.has_unconfirmed_input |= now.unconfirmed_inputs > 0;
        Ok(())
    }

    /// How many calls the turn has made, the program's own included.
    fn tool_calls(&self) -> u32 {
        let own = u32::try_from(self.own_calls.len()).unwrap_or(u32::MAX);
        self.calls.saturating_add(own)
    }

    /// Have the program work on one prompt to its end, serving what it asks
    /// for. `conversation` is the program's own to go on with, and becomes
    /// the one it says the work is part of.
    async fn round(
        &mut self,
        round: usize,
        handed: &Handed,
        conversation: &mut Option<String>,
        reply: &mut ReplySoFar<'_>,
    ) -> Result<(), Ended> {
        let request = self.request;
        let turn = &request.turn;
        let turn_id = request.turn_id();
        let config = turn.config();
        let tools = turn
            .dispatcher()
            .map(ToolDispatcher::tool_definitions)
            .unwrap_or_default();
        let (asks, mut asked) = mpsc::unbounded_channel();
        let effort = match request.effort.as_ref().map(|effort| &effort.control) {
            Some(EffortControl::Level { level }) => Some(*level),
            // No program is given another control (`Protocol::carries_effort`).
            _ => None,
        };
        let mut body = json!({
            "program": request.program.name(),
            "command": request.command,
            "model": request.model,
            "effort": effort,
            "conversation": conversation,
            "instructions": handed.instructions,
            "prompt": handed.prompt,
            "output_schema": config.output_schema,
            "tools": tools,
        });
        if !handed.images.is_empty() {
            body["images"] = json!(handed.images);
        }
        turn.send(AgentEvent::ProviderRequestPrepared {
            turn_id,
            round,
            at: chrono::Utc::now(),
            request: body.clone(),
        });
        let mut attempt = Attempt::open(request, round, body);
        let going_on = conversation.clone();
        let (heard, mut hearing) = mpsc::unbounded_channel();
        let taken_up = TakenUp::of(turn, reply.awaits_steps);
        let task = Task {
            results: taken_up.results.clone(),
            turn,
            previous: &self.sent,
            round,
            launcher: request.launcher.as_ref(),
            command: &request.command,
            directory: self.place.directory(),
            roots: self.place.roots(&config.allowed_paths),
            model: &request.model,
            effort,
            instructions: &handed.instructions,
            prompt: &handed.prompt,
            images: &handed.images,
            conversation: going_on.as_deref(),
            tools: &tools,
            output_schema: config.output_schema.as_ref(),
            asks,
            heard,
        };
        let closing = CancellationToken::new();
        let mut now = Round {
            number: round,
            ..Round::default()
        };
        let serving = requests::serve(
            self.state,
            turn,
            request.reach.as_deref(),
            round,
            &taken_up,
            &closing,
            &mut asked,
        );
        let program_loop = async {
            // Run the program and consume what it reports concurrently. Putting
            // `now.hear(...).await` inside a `select!` beside `working` stops
            // polling `working` while awaiting a fair storage lock, which
            // deadlocks whenever `working` already holds a queued waiter on
            // that same lock.
            let round_done = CancellationToken::new();
            let worker_outcome = async {
                // Dropped with this block where the turn stops first, which
                // stops the program. What it still waited for leave to do goes
                // with it.
                let mut working = self.worker.run(&task);
                let mut holds_too_much = self.worker.holds_too_much();
                let outcome = tokio::select! {
                    biased;
                    () = turn.stopped() => Err(Ended::Turn(AgentError::Cancelled)),
                    () = round_done.cancelled() => Err(Ended::Turn(AgentError::Cancelled)),
                    error = &mut holds_too_much => Err(Ended::Turn(error)),
                    done = &mut working => done.map_err(|failure| Ended::Program {
                        failure,
                        began: false,
                    }),
                };
                round_done.cancel();
                outcome
            };
            let hear_outcome = async {
                loop {
                    tokio::select! {
                        biased;
                        Some(heard) = hearing.recv() => {
                            if let Err(error) = now
                                .hear(self.state, request, heard, &mut attempt, conversation, reply)
                                .await
                            {
                                round_done.cancel();
                                break Err(Ended::Turn(error));
                            }
                        }
                        () = round_done.cancelled() => break Ok(()),
                    }
                }
            };
            let (worker_res, hear_res) = tokio::join!(worker_outcome, hear_outcome);
            let mut outcome = match (hear_res, worker_res) {
                (Err(error), _) => Err(error),
                (Ok(()), outcome) => outcome,
            };
            while let Ok(heard) = hearing.try_recv() {
                if let Err(error) = now
                    .hear(
                        self.state,
                        request,
                        heard,
                        &mut attempt,
                        conversation,
                        reply,
                    )
                    .await
                {
                    outcome = Err(Ended::Turn(error));
                }
            }
            // What is still being served is seen to its end: heard out where the
            // round completed, and stopped where the turn is ending, which it is
            // once a program has failed with anything of it taken up.
            let took_up = taken_up.any.load(Ordering::Relaxed);
            if match &outcome {
                Ok(()) => false,
                Err(Ended::Program { .. }) => took_up || now.began,
                Err(Ended::Turn(_)) => true,
            } {
                turn.stop();
            }
            closing.cancel();
            outcome
        };
        let (rest, outcome) = tokio::join!(serving, program_loop);
        let took_up = taken_up.any.load(Ordering::Relaxed);
        // What the program still tells of a round that is over, the last of
        // its reply and what its model took included, is the round's.
        if outcome.is_err() {
            for heard in self.worker.rest().await {
                let kept = now.hear(
                    self.state,
                    request,
                    heard,
                    &mut attempt,
                    conversation,
                    reply,
                );
                if let Err(error) = kept.await {
                    tracing::warn!(%error, "failed to record what a program did as its turn ended");
                }
            }
        }
        let calls = taken_up.calls.load(Ordering::Relaxed);
        // Not every program tells of a call of the session's tools.
        if taken_up.called.load(Ordering::Relaxed) && !now.contributed {
            now.credit(request);
        }
        self.calls = self.calls.saturating_add(calls);
        let calls = calls.saturating_add(u32::try_from(now.own_calls.len()).unwrap_or(u32::MAX));
        self.own_calls.extend(std::mem::take(&mut now.own_calls));
        let mut outcome = match (outcome, rest) {
            // A fatal tool error stops sibling calls first. The turn can
            // hear that stop before the last sibling has settled.
            (Ok(()) | Err(Ended::Turn(AgentError::Cancelled)), Err(error)) => {
                Err(Ended::Turn(error))
            }
            (Err(Ended::Program { failure, .. }), _) => Err(Ended::Program {
                failure,
                began: now.began || took_up,
            }),
            (outcome, _) => outcome,
        };
        if !now.reasoning.is_empty() {
            turn.send(AgentEvent::ProviderReasoningCaptured {
                turn_id,
                round,
                content: std::mem::take(&mut now.reasoning),
                details: None,
            });
        }
        let undecided = outcome.is_ok() && reply.awaits_steps;
        if outcome.is_ok()
            && !undecided
            && let Err(error) = now.completed(self.state, request, &taken_up.results).await
        {
            outcome = Err(Ended::Turn(error));
        }
        attempt.settle(&now, &outcome, undecided, &taken_up.results);
        turn.send(AgentEvent::ProviderRoundSettled {
            turn_id,
            round,
            at: chrono::Utc::now(),
            outcome: match &outcome {
                Ok(()) => ProviderRoundOutcome::Responded { tool_calls: calls },
                Err(Ended::Program { failure, .. }) => ProviderRoundOutcome::Failed {
                    message: request.failed(failure.clone()).0,
                },
                Err(Ended::Turn(_)) => ProviderRoundOutcome::Interrupted,
            },
        });
        self.has_unconfirmed_input |= !undecided && now.unconfirmed_inputs > 0;
        self.sent.extend(now.sent.drain());
        let whole = now.whole_usage();
        if outcome.is_ok() || now.usage.is_some() || now.unreported {
            self.usage = self.usage.zip(whole).map(|(turn, round)| {
                (
                    turn.0.saturating_add(round.input),
                    turn.1.saturating_add(round.output),
                )
            });
            let reported = now.usage.unwrap_or_default().reported();
            self.cached.add(CachedInput::of(&reported));
        }
        if undecided {
            self.undecided = Some(Undecided {
                now,
                attempt,
                results: taken_up.results.clone(),
            });
        }
        // A round that failed or was stopped took its tokens all the same.
        match self.record_usage().await {
            Err(error) if outcome.is_ok() => Err(Ended::Turn(error)),
            Err(error) => {
                tracing::warn!(%error, "failed to record the tokens a program took");
                outcome
            }
            Ok(()) => outcome,
        }
    }

    /// Keep the tokens the turn has taken, where its rounds reported them.
    async fn record_usage(&self) -> Result<(), AgentError> {
        if let Some((input, output)) = self.usage.filter(|usage| *usage != (0, 0)) {
            self.state
                .storage
                .update_tokens(self.request.turn_id(), input.into(), output.into())
                .await?;
        }
        Ok(())
    }
}

/// Where a program works.
struct Place {
    working_directory: std::path::PathBuf,
    /// An empty folder to stand in, for a session whose files are on another
    /// machine.
    stand_in: Option<tempfile::TempDir>,
}

impl Place {
    fn of(request: &ProgramTurn) -> Result<Self, AgentError> {
        if request.reach.is_some() {
            return Ok(Self {
                working_directory: request.turn.config().working_directory.clone(),
                stand_in: None,
            });
        }
        let stand_in = tempfile::tempdir().map_err(|error| {
            AgentError::InvalidConfig(format!(
                "a folder for {} to work in could not be made: {error}",
                request.program.name()
            ))
        })?;
        Ok(Self {
            working_directory: stand_in.path().to_owned(),
            stand_in: Some(stand_in),
        })
    }

    fn directory(&self) -> &std::path::Path {
        &self.working_directory
    }

    fn roots<'a>(&'a self, session: &'a [std::path::PathBuf]) -> &'a [std::path::PathBuf] {
        match self.stand_in {
            Some(_) => std::slice::from_ref(&self.working_directory),
            None => session,
        }
    }
}

async fn last_finished_call(
    state: &AppState,
    offer: &InputOffer,
) -> Result<Option<i32>, AgentError> {
    let calls = state.storage.list_tool_calls_by_turn(offer.turn_id).await?;
    Ok(calls
        .iter()
        .filter(|call| {
            call.parent_call_id.is_none()
                && usize::try_from(call.provider_round) == Ok(offer.round)
                && call.status.is_some()
        })
        .map(|call| call.position)
        .max())
}

impl Round {
    async fn hear(
        &mut self,
        state: &AppState,
        request: &ProgramTurn,
        heard: Heard,
        attempt: &mut Attempt<'_>,
        conversation: &mut Option<String>,
        reply: &mut ReplySoFar<'_>,
    ) -> Result<(), AgentError> {
        match heard {
            Heard::WorksOn(what) => attempt.works_on(what),
            Heard::Conversation(id) => *conversation = Some(id),
            Heard::TookUp => self.began = true,
            Heard::InputSent(id) => {
                self.began = true;
                self.sent.insert(id);
                self.unconfirmed_inputs += 1;
            }
            Heard::InputTaken(offer) => {
                let after = last_finished_call(state, &offer).await?;
                self.inputs.push((offer, after));
            }
            Heard::InputSubmitted(offer) => {
                self.began = true;
                self.sent.insert(offer.origin.message_id());
                let after_call_position = last_finished_call(state, &offer).await?;
                self.unconfirmed_inputs += 1;
                let request_of = ReceivedBy::SentToProgram {
                    program: request.program.name().to_owned(),
                    after_call_position,
                };
                self.received(state, request, vec![(offer, request_of)], false)
                    .await?;
            }
            Heard::InputsAnswered {
                request_id,
                sequence,
                whole,
            } => {
                let taken = std::mem::take(&mut self.inputs).into_iter();
                let taken = taken.map(|(offer, after_call_position)| {
                    let by = ReceivedBy::Program {
                        request_id: request_id.clone(),
                        sequence,
                        after_call_position,
                    };
                    (offer, by)
                });
                // Words that wait for steps show nothing yet. A call does.
                let answered = whole && (!reply.awaits_steps || self.called);
                self.called = false;
                self.received(state, request, taken.collect(), answered)
                    .await?;
            }
            Heard::Called => {
                self.credit(request);
                self.called = true;
                self.answered_so_far(state, request).await?;
            }
            Heard::Model { model, provider } => {
                self.model = Some(TurnServingModel {
                    model_id: model,
                    provider: provider.unwrap_or_else(|| request.program.maker().to_owned()),
                    provider_id: Some(request.provider_id.clone()),
                });
            }
            Heard::Text { message, text } => {
                self.credit(request);
                // Steps have yet to settle these words, and a round cut off
                // before they do keeps none of them.
                if !reply.awaits_steps {
                    self.replied = true;
                    self.answered_so_far(state, request).await?;
                }
                reply.push(message, &text);
            }
            Heard::Reasoning(text) => {
                self.credit(request);
                self.reasoning.push_str(&text);
            }
            Heard::ModelCall { usage, finished } => {
                // One cut short brought nothing the turn has not heard.
                if finished {
                    self.credit(request);
                }
                match usage {
                    Some(usage) => {
                        self.usage = Some(self.usage.unwrap_or_default().and(usage));
                    }
                    None => self.unreported = true,
                }
                let mut calls = CallsOf::the(request);
                if let Some(model) = &self.model {
                    calls.serving.clone_from(&model.model_id);
                }
                calls.keep(state, heard).await;
            }
            heard => {
                if let Heard::Did { item, .. } = &heard {
                    requests::note_what_stopped(&request.turn, request.reach.as_deref(), item)
                        .await;
                }
                if let Heard::Began(call) | Heard::Did { call, .. } = &heard {
                    self.credit(request);
                    self.own_calls.insert(call.id.clone());
                }
                let calls = &mut CallsOf::the(request);
                record_work(state, request, calls, self.number, heard).await?;
            }
        }
        Ok(())
    }

    /// The program's model got these messages. The person's own must never be
    /// acted on twice, so that alone settles them. A post is settled once the
    /// model has `answered`: one it never got to is owed to its reader, and
    /// one read twice does no harm.
    async fn received(
        &mut self,
        state: &AppState,
        request: &ProgramTurn,
        inputs: Vec<(InputOffer, ReceivedBy)>,
        answered: bool,
    ) -> Result<(), AgentError> {
        let (settled, unanswered): (Vec<_>, Vec<_>) = inputs
            .into_iter()
            .map(|(offer, request)| InputReceipt { offer, request })
            .partition(|receipt| {
                answered || matches!(receipt.offer.origin, InputOrigin::Person { .. })
            });
        self.unanswered.extend(unanswered);
        self.settle(state, request, settled).await
    }

    /// The model has finished, and the turn keeps what came of it.
    async fn completed(
        &mut self,
        state: &AppState,
        request: &ProgramTurn,
        results: &requests::Results,
    ) -> Result<(), AgentError> {
        results.read();
        self.replied = true;
        self.answered_so_far(state, request).await
    }

    /// The model has spoken, made a call or ended the round, with everything
    /// it was handed so far behind it.
    async fn answered_so_far(
        &mut self,
        state: &AppState,
        request: &ProgramTurn,
    ) -> Result<(), AgentError> {
        let answered = std::mem::take(&mut self.unanswered);
        self.settle(state, request, answered).await
    }

    async fn settle(
        &mut self,
        state: &AppState,
        request: &ProgramTurn,
        receipts: Vec<InputReceipt>,
    ) -> Result<(), AgentError> {
        if receipts.is_empty() {
            return Ok(());
        }
        for receipt in receipts {
            state.storage.confirm_program_steering(receipt).await?;
            self.unconfirmed_inputs -= 1;
        }
        request.turn.send(AgentEvent::RequestInputsSettled);
        Ok(())
    }

    /// Something has come of the model at work, so it has served the turn.
    /// One a program only names, or that was stopped before it answered, has
    /// not.
    fn credit(&mut self, request: &ProgramTurn) {
        self.began = true;
        self.contributed = true;
        if self.model == self.served {
            return;
        }
        self.served.clone_from(&self.model);
        if let Some(model) = self.model.clone() {
            request.turn.send(AgentEvent::RuntimeModelServed {
                turn_id: request.turn_id(),
                model,
            });
        }
    }

    /// What its model calls took together, where every one of them said: a
    /// total that leaves a call out would read as the whole of it.
    fn whole_usage(&self) -> Option<CallUsage> {
        self.usage.filter(|_| !self.unreported)
    }
}

/// Record and show what the program did itself in `round`, where `heard` is
/// of that, and record what it says of its model `calls`.
async fn record_work(
    state: &AppState,
    request: &ProgramTurn,
    calls: &mut CallsOf,
    round: usize,
    heard: Heard,
) -> Result<(), AgentError> {
    let Some(heard) = calls.keep(state, heard).await else {
        return Ok(());
    };
    match heard {
        Heard::Began(call) => {
            let recorded = request.turn.began_itself(&call, round).await;
            in_the_record(state, request, "tool_call", recorded).await
        }
        Heard::Did { call, end, item } => {
            note(state, request, &call.tool, item).await?;
            let recorded = request.turn.did_itself(&call, round, end).await;
            in_the_record(state, request, "tool_call", recorded).await
        }
        Heard::Noted { kind, item } => note(state, request, &kind, item).await,
        Heard::Untold { what, why } => lacks(state, request, what, &why).await.map_err(|_| {
            AgentError::RequiredStepFailed(
                "Nothing could be written to this turn's record, so the turn was stopped.".into(),
            )
        }),
        _ => Ok(()),
    }
}

/// The kind of thing `heard` tells the program did, and how the program tells
/// it, where it is of that.
fn kept_as(heard: Heard) -> Option<(String, Value)> {
    match heard {
        Heard::Did { call, item, .. } => Some((call.tool, item)),
        Heard::Noted { kind, item } => Some((kind, item)),
        _ => None,
    }
}

/// Keep `item` of the program's work as the program tells it.
async fn note(
    state: &AppState,
    request: &ProgramTurn,
    summary: &str,
    item: Value,
) -> Result<(), AgentError> {
    let recorded = record_audit(
        &state.storage,
        request.turn.execution(),
        "installed_program_item",
        summary,
        json!({ "program": request.program.name(), "item": item }),
    )
    .await;
    in_the_record(state, request, "installed_program_item", recorded).await
}

/// See to it that the turn's record says what it lacks where `recorded`
/// failed, or that the turn fails.
async fn in_the_record(
    state: &AppState,
    request: &ProgramTurn,
    what: &'static str,
    recorded: Result<(), swage_core::StorageError>,
) -> Result<(), AgentError> {
    let Err(error) = recorded else {
        return Ok(());
    };
    lacks(state, request, what, &error)
        .await
        .map_err(|_| error.into())
}

/// Have the turn's record say that it lacks `what`, and `why`.
async fn lacks(
    state: &AppState,
    request: &ProgramTurn,
    what: &'static str,
    why: &(dyn std::fmt::Display + Send + Sync),
) -> Result<(), swage_core::GatewayError> {
    let execution = request.turn.execution();
    crate::record_durability::record_reconstruction_gap(
        state.storage.as_ref(),
        Some(execution.session_id),
        execution.turn_id,
        what,
        why,
    )
    .await
}

/// Write one entry of the turn's audit record.
async fn record_audit(
    storage: &Arc<dyn Storage>,
    execution: &TurnExecutionContext,
    event_kind: &str,
    summary: &str,
    metadata: Value,
) -> Result<(), swage_core::StorageError> {
    storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(execution.session_id),
            entity_kind: "turn".to_owned(),
            entity_id: execution.turn_id.to_string(),
            event_kind: event_kind.to_owned(),
            summary: summary.to_owned(),
            metadata,
        })
        .await
        .map(drop)
}

/// The turn whose model calls a program tells of, and what they are recorded
/// under. A call can be told of once the turn itself has gone.
#[derive(Clone)]
struct CallsOf {
    execution: TurnExecutionContext,
    provider_id: String,
    /// The model that serves the reply: the one the turn asked for, until the
    /// program names another.
    serving: String,
}

impl CallsOf {
    fn the(request: &ProgramTurn) -> Self {
        Self {
            execution: *request.turn.execution(),
            provider_id: request.provider_id.clone(),
            serving: request.model.clone(),
        }
    }

    /// Record what `heard` says of the program's model calls, and give back
    /// anything else.
    async fn keep(&mut self, state: &AppState, heard: Heard) -> Option<Heard> {
        match heard {
            Heard::Model { model, .. } => self.serving = model,
            Heard::ModelCall { usage, finished } => {
                let model = self.serving.clone();
                self.record(state, model, usage, Part::Program, finished)
                    .await;
            }
            // An agent can run on another model than the turn's, so where the
            // program names none for it, its model is not known and has no
            // price.
            Heard::AgentCall { model, usage } => {
                self.record(state, model.unwrap_or_default(), usage, Part::Beside, true)
                    .await;
                turn_cost::correct(self.execution.turn_id).await;
            }
            Heard::AgentCutOff => {
                turn_cost::call_untold(self.execution.turn_id);
                turn_cost::correct(self.execution.turn_id).await;
            }
            heard => return Some(heard),
        }
        None
    }

    /// Record one model call the program made, in the turn's cost and the
    /// record of prompt-cache use, from the use it reported, if it reported
    /// any: all of it where the call `finished`. The program sends its
    /// requests itself, so the call is judged by its own report alone, and
    /// has no `completion` event for its record to name.
    async fn record(
        &self,
        state: &AppState,
        model: String,
        usage: Option<CallUsage>,
        part: Part,
        finished: bool,
    ) {
        let reported = usage.unwrap_or_default().reported();
        let observation = swage_storage::PromptCacheObservation {
            call_id: Uuid::new_v4(),
            observed_at: chrono::Utc::now(),
            provider_id: self.provider_id.clone(),
            model,
            session_id: Some(self.execution.session_id),
            turn_id: Some(self.execution.turn_id),
            input_tokens: usage.map(|usage| usage.input),
            cache_read_tokens: reported.cache_read_input_tokens,
            cache_write_tokens: reported.cache_write_input_tokens,
            cache_write_long_tokens: reported.cache_write_long_input_tokens,
            output_tokens: usage.map(|usage| usage.output),
            verdict: crate::prompt_cache::Judgement::alone(&reported).verdict,
            changed_at: None,
            wait_ms: None,
            expected_tokens: None,
            stated_lifetime_seconds: None,
        };
        crate::model_calls::record_program_call(state, observation, part, finished).await;
    }
}
