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
//! - [`program`] says what a turn asks of a program, and [`claude`] and
//!   [`antigravity`] each speak one program's protocol.
//! - [`process`] starts a program and passes its messages.

pub(crate) mod account;
mod antigravity;
mod claude;
mod link;
pub(crate) mod process;
pub(crate) mod program;
mod reach;
mod requests;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};
use swage_agent::event::SchemaValidationError;
use swage_agent::extraction::extract_json_values;
use swage_agent::model_call::{ModelCallSteps, ModelReply, ReplyCalls};
use swage_agent::schema_contract::{output_correction, output_requirements};
use swage_agent::{AgentError, AgentEvent, HostedTurn, OutboundMessage, ProviderRoundOutcome};
use swage_core::{
    ChatMessage, EffortControl, FinishReason, ProviderError, ResolvedEffort, Role, TokenUsage,
};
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

use self::link::ToolLink;
use self::process::Launcher;
use self::program::{CallUsage, Failure, Heard, Program, Task};
use self::requests::TakenUp;
use crate::state::AppState;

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
        let words = match failure {
            Failure::NotStarted(why) => format!(
                "{name} could not be started on the computer Swage runs on: {why}. Check that it is installed there"
            ),
            Failure::SignedOut => format!(
                "{name} is not signed in on the computer Swage runs on. Run `{}` in a terminal there, then send the message again",
                account::sign_in_command(self.program, &self.command)
            ),
            Failure::NotOnPlan(how) => format!(
                "{name} would run this turn on '{how}' and not on your {plan}, so it was not run. Run `{}` in a terminal on the computer Swage runs on to sign in with your {plan}, then send the message again",
                account::sign_in_command(self.program, &self.command),
                plan = self.program.plan(),
            ),
            Failure::Failed(why) => format!("{name} did not finish the turn: {why}"),
        };
        let error = AgentError::ProviderFailed(ProviderError::InvalidResponse(words.clone()));
        (words, error)
    }

    /// What a conversation the program kept has to match for this turn to
    /// go on with it: the program keeps one by where it was held.
    fn setup(&self) -> String {
        let config = self.turn.config();
        json!({
            "provider": self.provider_id,
            "program": self.program.name(),
            "command": self.command,
            "directory": config.working_directory,
            "roots": config.allowed_paths,
        })
        .to_string()
    }

    /// The program's own conversation that holds this thread as it stands:
    /// one that served its last turn. Where another model answered since, or
    /// a turn ended short, what the program kept is not what was said.
    async fn kept_conversation(
        &self,
        storage: &dyn Storage,
    ) -> Result<Option<ProgramConversation>, AgentError> {
        // Without the session's files here the program works in a folder of
        // the turn's own, and finds what it kept there no more.
        if self.reach.is_none() {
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
        Ok((last == Some(kept.last_turn_id) && kept.setup == self.setup()).then_some(kept))
    }
}

/// The turn's context as a program is handed it.
#[derive(Debug, PartialEq)]
struct Handed {
    instructions: String,
    prompt: String,
}

impl Handed {
    /// Everything, for a program that knows nothing of the conversation.
    fn whole(context: &[ChatMessage], user_message: &str) -> Self {
        let asked: Vec<_> = context
            .iter()
            .enumerate()
            .filter(|(at, message)| is_asked(context, *at, message))
            .map(|(_, message)| message.text_content())
            .collect();
        Self {
            instructions: instructions(context, &said_before(context)),
            prompt: if asked.is_empty() {
                user_message.to_owned()
            } else {
                asked.join("\n\n")
            },
        }
    }

    /// What is new to a program that holds the conversation up to its last
    /// reply, all but what was `said_before` it began.
    fn since_last_reply(context: &[ChatMessage], user_message: &str, said_before: &str) -> Self {
        let since = context
            .iter()
            .rposition(|message| message.role() == Role::Assistant)
            .map_or(0, |at| at + 1);
        let prompt = texts_by(Role::User, &context[since..]).join("\n\n");
        Self {
            instructions: instructions(context, said_before),
            prompt: if prompt.is_empty() {
                user_message.to_owned()
            } else {
                prompt
            },
        }
    }
}

/// Whether `message`, at `at`, is part of what the turn is to answer: the
/// person's last message with whatever was delivered to the thread after it,
/// or the last delivery where no person spoke. A tool's results are kept
/// under the same role and are neither.
fn is_asked(context: &[ChatMessage], at: usize, message: &ChatMessage) -> bool {
    let to_answer =
        |message: &ChatMessage| message.role() == Role::User && !message.carries_tool_result();
    to_answer(message)
        && context
            .iter()
            .rposition(ChatMessage::is_from_person)
            .or_else(|| context.iter().rposition(to_answer))
            .is_some_and(|from| at >= from)
}

fn texts_by(role: Role, messages: &[ChatMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.role() == role)
        .map(ChatMessage::text_content)
        .collect()
}

/// What was said and done before what the turn is to answer: each message under
/// its speaker's name, the tools called and what they returned among them.
fn said_before(context: &[ChatMessage]) -> String {
    let before: Vec<_> = context
        .iter()
        .enumerate()
        .filter(|(at, message)| message.role() != Role::System && !is_asked(context, *at, message))
        .map(|(_, message)| message.clone())
        .collect();
    swage_core::transcript_for_model_context(&before)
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
        refused: String::new(),
        current: String::new(),
        message: String::new(),
        awaits_steps: request.serves_after(),
        recorded: false,
    };
    // How the turn's views are told of a failure, where the error itself
    // does not word it for them.
    let mut told = None;
    let error = match run_model(&state, &request, &mut reply, &mut told).await {
        Ok(sent) => return Ok(sent),
        Err(error) => error,
    };
    turn.stop();
    let shutdown = || state.turn_interruption.get().cloned();
    let mut failed = None;
    let ending = match &error {
        AgentError::Cancelled => match shutdown() {
            Some(reason) => TurnEnding::ShutDown(reason),
            None => TurnEnding::Cancelled,
        },
        AgentError::ApprovalTimedOut | AgentError::ToolQuestionTimedOut => {
            TurnEnding::Interrupted(error.to_string())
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
            match state
                .turn_ownership
                .session(turn.execution().session_id)
                .conclude_failure(request.turn_id(), &explanation)
                .await
            {
                TurnState::Cancelled => TurnEnding::Cancelled,
                TurnState::Interrupted => TurnEnding::ShutDown(
                    shutdown().unwrap_or_else(|| crate::shutdown::TURN_SHUTDOWN_REASON.to_owned()),
                ),
                _ => TurnEnding::Failed(explanation),
            }
        }
    };
    let ended = turn.end_short(reply.kept().as_deref(), ending).await;
    if let Some(failed) = failed.filter(|_| ended == Some(TurnState::Failed)) {
        turn.send(failed);
    }
    // A Stop that came before the failure is what the turn's views are told.
    Err(if ended == Some(TurnState::Cancelled) {
        AgentError::Cancelled
    } else {
        error
    })
}

async fn run_model(
    state: &AppState,
    request: &ProgramTurn,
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
    let context = match request.model_call_steps.as_ref() {
        Some(steps) => tokio::select! {
            biased;
            () = turn.stopped() => return Err(AgentError::Cancelled),
            context = steps.before(1, turn.context().to_vec()) => context,
        },
        None => turn.context().to_vec(),
    };
    request.required_step_error()?;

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
    let whole = || with_requirements(Handed::whole(&context, &request.user_message));

    let (mut handed, mut conversation, mut before) =
        match request.kept_conversation(storage.as_ref()).await? {
            Some(kept) => {
                let new =
                    Handed::since_last_reply(&context, &request.user_message, &kept.said_before);
                (with_requirements(new), Some(kept.id), kept.said_before)
            }
            None => (whole(), None, said_before(&context)),
        };
    let mut work = Work {
        state,
        request,
        place: Place::of(request)?,
        calls: 0,
        usage: Some((0, 0)),
        cached: CachedInput::default(),
    };
    let mut round = 0;
    let mut attempt = 0;
    let structured_output = loop {
        reply.awaits_steps = request.serves_after();
        round += 1;
        let kept = conversation.is_some() && attempt == 0;
        let ended = work.round(round, &handed, &mut conversation, reply).await;
        match ended {
            Ok(()) => {}
            // The program may have lost or cleared the conversation it
            // kept. Nothing came of asking for it, so the turn starts over
            // with a new one.
            Err(Ended::Program { began: false, .. }) if kept => {
                conversation = None;
                before = said_before(&context);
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
        handed.prompt = output_correction(&errors, requirements);
        turn.send(AgentEvent::OutputSchemaRetry {
            turn_id,
            attempt,
            max_retries: config.max_output_retries,
            errors,
        });
    };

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
    if let Some(id) = conversation {
        let kept = ProgramConversation {
            id,
            setup: request.setup(),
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
        tool_calls_count: work.calls,
        structured_output: structured_output.clone(),
    });
    let (input_tokens, output_tokens) = work.usage.unwrap_or_default();
    Ok(OutboundMessage {
        incomplete_reason: None,
        response,
        turn_id,
        input_tokens,
        output_tokens,
        tool_calls_count: work.calls,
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

/// The turn's work across the rounds of it.
struct Work<'a> {
    state: &'a AppState,
    request: &'a ProgramTurn,
    place: Place,
    /// How many calls of the session's tools the program has made.
    calls: u32,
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
    model: Option<TurnServingModel>,
    reasoning: String,
    /// Whether anything has come of it: words, an action, a finished call of
    /// the model or a call of a tool.
    began: bool,
    usage: Option<(u32, u32)>,
    cached: CachedInput,
}

impl Work<'_> {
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
        let link = ToolLink::open(tools, asks.clone()).await.map_err(|error| {
            Ended::Turn(AgentError::InvalidConfig(format!(
                "the session's tools could not be served: {error}"
            )))
        })?;
        let effort = match request.effort.as_ref().map(|effort| &effort.control) {
            Some(EffortControl::Level { level }) => Some(*level),
            // No program is given another control (`Protocol::carries_effort`).
            _ => None,
        };
        turn.send(AgentEvent::ProviderRequestPrepared {
            turn_id,
            round,
            request: json!({
                "program": request.program.name(),
                "command": request.command,
                "model": request.model,
                "effort": effort,
                "conversation": conversation,
                "instructions": handed.instructions,
                "prompt": handed.prompt,
                "tools": link.tools(),
            }),
        });
        let going_on = conversation.clone();
        let (heard, mut hearing) = mpsc::unbounded_channel();
        let task = Task {
            launcher: request.launcher.as_ref(),
            command: &request.command,
            directory: self.place.directory(),
            roots: self.place.roots(&config.allowed_paths),
            model: &request.model,
            effort,
            instructions: &handed.instructions,
            prompt: &handed.prompt,
            conversation: going_on.as_deref(),
            link: &link,
            asks,
            heard,
        };
        let mut now = Round::default();
        let closing = CancellationToken::new();
        let taken_up = TakenUp::default();
        let mut serving = Box::pin(requests::serve(
            self.state,
            turn,
            request.reach.as_deref(),
            round,
            &taken_up,
            &closing,
            &mut asked,
        ));
        let mut served = false;
        let mut outcome = {
            // Dropped with this block where the turn stops first, which
            // stops the program.
            let mut working = Box::pin(request.program.run(&task));
            loop {
                tokio::select! {
                    biased;
                    () = turn.stopped() => break Err(Ended::Turn(AgentError::Cancelled)),
                    Some(heard) = hearing.recv() => {
                        if let Err(error) =
                            now.hear(self.state, request, heard, conversation, reply).await
                        {
                            break Err(Ended::Turn(error));
                        }
                    }
                    result = &mut serving => {
                        served = true;
                        break result.map_err(Ended::Turn);
                    }
                    done = &mut working => break done.map_err(|failure| Ended::Program {
                        failure,
                        began: false,
                    }),
                }
            }
        };
        while let Ok(heard) = hearing.try_recv() {
            if let Err(error) = now
                .hear(self.state, request, heard, conversation, reply)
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
            Err(Ended::Program { .. }) => took_up,
            Err(Ended::Turn(_)) => true,
        } {
            turn.stop();
        }
        closing.cancel();
        let rest = if served { Ok(()) } else { serving.await };
        let calls = taken_up.calls.load(Ordering::Relaxed);
        self.calls += calls;
        let outcome = match (outcome, rest) {
            (Ok(()), Err(error)) => Err(Ended::Turn(error)),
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
        turn.send(AgentEvent::ProviderRoundSettled {
            turn_id,
            round,
            outcome: match &outcome {
                Ok(()) => ProviderRoundOutcome::Responded { tool_calls: calls },
                Err(Ended::Program { failure, .. }) => ProviderRoundOutcome::Failed {
                    message: request.failed(failure.clone()).0,
                },
                Err(Ended::Turn(_)) => ProviderRoundOutcome::Interrupted,
            },
        });
        if outcome.is_ok() || now.usage.is_some() {
            self.usage = self.usage.zip(now.usage).map(|(turn, round)| {
                (
                    turn.0.saturating_add(round.0),
                    turn.1.saturating_add(round.1),
                )
            });
            self.cached.add(now.cached);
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

impl Round {
    async fn hear(
        &mut self,
        state: &AppState,
        request: &ProgramTurn,
        heard: Heard,
        conversation: &mut Option<String>,
        reply: &mut ReplySoFar<'_>,
    ) -> Result<(), AgentError> {
        let turn = &request.turn;
        match heard {
            Heard::Conversation(id) => *conversation = Some(id),
            Heard::Model(model_id) => {
                let model = TurnServingModel {
                    model_id,
                    provider: request.program.maker().to_owned(),
                    provider_id: Some(request.provider_id.clone()),
                };
                if self.model.as_ref() != Some(&model) {
                    self.model = Some(model.clone());
                    turn.send(AgentEvent::RuntimeModelServed {
                        turn_id: request.turn_id(),
                        model,
                    });
                }
            }
            Heard::Text { message, text } => {
                self.began = true;
                reply.push(message, &text);
            }
            Heard::Reasoning(text) => {
                self.began = true;
                self.reasoning.push_str(&text);
            }
            Heard::ModelCall { usage, finished } => {
                // One cut short brought nothing the turn has not heard.
                self.began |= finished;
                let (input, output) = self.usage.unwrap_or_default();
                self.usage = Some((
                    input.saturating_add(usage.input),
                    output.saturating_add(usage.output),
                ));
                self.cached.add(CachedInput {
                    read: usage.cache_read.unwrap_or(0),
                    written: usage.cache_write.unwrap_or(0),
                    written_for_longer: usage.cache_write_long.unwrap_or(0),
                });
                record_cache_use(state, request, usage, finished, self.model.as_ref()).await;
            }
            Heard::Did(item) => {
                self.began = true;
                let recorded = record_audit(
                    &state.storage,
                    turn.execution(),
                    "installed_program_item",
                    item["name"].as_str().unwrap_or("item"),
                    json!({ "program": request.program.name(), "item": item }),
                )
                .await;
                // The record says what it lacks, or the turn fails.
                if let Err(error) = recorded {
                    crate::record_durability::record_reconstruction_gap(
                        state.storage.as_ref(),
                        Some(turn.execution().session_id),
                        turn.execution().turn_id,
                        "installed_program_item",
                        &error,
                    )
                    .await
                    .map_err(|_| error)?;
                }
            }
        }
        Ok(())
    }
}

/// Write one entry of the turn's audit record.
async fn record_audit(
    storage: &Arc<dyn Storage>,
    execution: &swage_agent::context::TurnExecutionContext,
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

/// Record one model call the program made, in the turn's cost and the record
/// of prompt-cache use, from the use it reported: all of it where the call
/// `finished`. The program sends its requests itself, so the call is judged
/// by its own report alone, and has no `completion` event for its record to
/// name.
async fn record_cache_use(
    state: &AppState,
    request: &ProgramTurn,
    usage: CallUsage,
    finished: bool,
    serving: Option<&TurnServingModel>,
) {
    let reported = TokenUsage::new(usage.input, usage.output).with_cache(
        usage.cache_read,
        usage.cache_write,
        usage.cache_write_long,
    );
    let observation = swage_storage::PromptCacheObservation {
        call_id: Uuid::new_v4(),
        observed_at: chrono::Utc::now(),
        provider_id: request.provider_id.clone(),
        model: serving.map_or_else(|| request.model.clone(), |model| model.model_id.clone()),
        session_id: Some(request.turn.execution().session_id),
        turn_id: Some(request.turn_id()),
        input_tokens: Some(usage.input),
        cache_read_tokens: usage.cache_read,
        cache_write_tokens: usage.cache_write,
        cache_write_long_tokens: usage.cache_write_long,
        output_tokens: Some(usage.output),
        verdict: crate::prompt_cache::Judgement::alone(&reported).verdict,
        changed_at: None,
        wait_ms: None,
        expected_tokens: None,
        stated_lifetime_seconds: None,
    };
    let part = crate::completion_record::turn_cost::Part::Program;
    crate::model_calls::record_program_call(state, observation, part, finished).await;
}
