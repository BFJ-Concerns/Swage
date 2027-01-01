//! The makers' programs a turn can run in, and what a turn asks of one.
//!
//! A program is handed one prompt and works on it to the end: its own agent
//! calls its maker's model as often as it needs, on the sign-in the program
//! holds. Each program has a driver, a [`Worker`] that speaks its protocol
//! ([`super::claude`], [`super::antigravity`], [`super::codex`]); everything
//! else about the turn is the same whichever it is.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::Value;
use swage_agent::{AgentError, OwnCall, OwnCallEnd};
use swage_config::Protocol;
use swage_core::{Effort, TokenUsage};
use tokio::sync::mpsc;

use super::process::{Launcher, Running};
use super::requests::Asked;
use super::{ProgramTurn, antigravity, claude, codex};
use crate::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Program {
    Antigravity,
    ClaudeCode,
    Codex,
}

impl Program {
    /// The program a provider of `protocol` runs its turns in, where it has
    /// one.
    pub(crate) fn of(protocol: &Protocol) -> Option<Self> {
        match protocol {
            Protocol::Antigravity => Some(Self::Antigravity),
            Protocol::ClaudeSubscription => Some(Self::ClaudeCode),
            Protocol::Codex => Some(Self::Codex),
            Protocol::OpenAi
            | Protocol::OpenAiResponses
            | Protocol::Anthropic
            | Protocol::Google
            | Protocol::OpenRouter
            | Protocol::Plugin => None,
        }
    }

    /// What the program is installed as.
    pub(crate) fn default_command(self) -> &'static str {
        match self {
            Self::Antigravity => "agy",
            Self::ClaudeCode => "claude",
            Self::Codex => "codex",
        }
    }

    /// What a person knows the program by.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    /// Who the program's models are reached through, as the record names it
    /// where the program does not say.
    pub(crate) fn maker(self) -> &'static str {
        match self {
            Self::Antigravity => "google",
            Self::ClaudeCode => "anthropic",
            Self::Codex => "openai",
        }
    }

    /// Who a person signs in to the program as for its turns to run on
    /// their plan.
    pub(super) fn plan(self) -> &'static str {
        match self {
            Self::Antigravity => "Google account",
            Self::ClaudeCode => "Claude subscription",
            Self::Codex => "ChatGPT account",
        }
    }

    /// Whether a person may have the program's turns run on whatever it is
    /// set up with, in place of their plan.
    pub(crate) fn may_use_own_setup(self) -> bool {
        match self {
            Self::ClaudeCode => true,
            Self::Antigravity | Self::Codex => false,
        }
    }

    /// What does the work of `request` in the program.
    pub(super) async fn worker<'a>(
        self,
        state: &'a AppState,
        request: &'a ProgramTurn,
    ) -> Result<Box<dyn Worker + 'a>, AgentError> {
        Ok(match self {
            Self::Antigravity => Box::new(antigravity::Antigravity),
            Self::ClaudeCode => Box::new(claude::ClaudeCode {
                on_own_setup: request.on_own_setup,
            }),
            Self::Codex => Box::new(codex::Codex::of(state, request).await?),
        })
    }
}

/// One program at a turn's work, over every prompt the turn has for it.
#[async_trait]
pub(super) trait Worker: Send + Sync {
    /// What this driver opens a conversation with that the program then
    /// keeps, and that a later turn has to match to go on with it.
    fn opens_with(&self) -> Value {
        Value::Null
    }

    /// Whether the program finds a conversation it kept only from the folder
    /// it was held in.
    fn keeps_by_folder(&self) -> bool {
        true
    }

    /// Whether the program can still go on with `conversation`, which it
    /// kept, and be heard in full on it.
    async fn still_has(&self, _conversation: &str) -> bool {
        true
    }

    /// Work on one prompt to its end. Dropped before that, it stops. Leave
    /// the program asked for and has not been given by its end is wanted no
    /// more.
    async fn run(&self, task: &Task<'_>) -> Result<(), Failure>;

    /// Resolves, with the error that ends the turn, once the program holds
    /// more than the session does and cannot be held to less.
    async fn holds_too_much(&self) -> AgentError {
        std::future::pending().await
    }

    /// What is left to tell of the work now that a round has failed or been
    /// stopped, or the turn is ending otherwise: what the program has said
    /// and nobody has heard yet, its reply and usage included, and what it
    /// began and has not ended, as far as that got.
    async fn rest(&self) -> Vec<Heard> {
        Vec::new()
    }

    /// Stop whatever of the turn's work still goes on, now that the turn has
    /// ended and its ending is on the record. Says what the program did since
    /// [`Self::rest`] was asked, as soon as it is known.
    async fn leave(&self, _told: mpsc::UnboundedSender<Heard>) {}
}

/// One prompt for a program to work on.
pub(super) struct Task<'a> {
    pub(super) round: usize,
    pub(super) turn: &'a swage_agent::HostedTurn,
    pub(super) previous: &'a std::collections::HashSet<uuid::Uuid>,
    pub(super) launcher: &'a dyn Launcher,
    pub(super) command: &'a str,
    pub(super) directory: &'a Path,
    /// Where the session works, its directory included.
    pub(super) roots: &'a [PathBuf],
    pub(super) model: &'a str,
    pub(super) effort: Option<Effort>,
    /// What the model is told beyond the program's own instructions.
    pub(super) instructions: &'a str,
    pub(super) prompt: &'a str,
    pub(super) images: &'a [String],
    /// The program's own conversation to go on with; a new one without.
    pub(super) conversation: Option<&'a str>,
    /// The session's tools, as the turn's dispatcher defines them.
    pub(super) tools: &'a [Value],
    /// The shape the reply is to have, which the instructions say too.
    pub(super) output_schema: Option<&'a Value>,
    pub(super) asks: mpsc::UnboundedSender<Asked>,
    /// Mark earlier results as read at the model's reply or tool request.
    /// By the time the turn processes events, later results may be in.
    pub(super) results: super::requests::Results,
    pub(super) heard: mpsc::UnboundedSender<Heard>,
}

impl Task<'_> {
    pub(super) fn opening(&self) -> Vec<swage_core::ContentPart> {
        use swage_core::ContentPart;
        let mut parts = vec![ContentPart::Text {
            text: self.prompt.to_owned(),
        }];
        parts.extend(
            self.images
                .iter()
                .map(|url| ContentPart::ImageUrl { url: url.clone() }),
        );
        parts
    }

    pub(super) fn offers(&self) -> impl futures::Stream<Item = super::inputs::Candidate> + '_ {
        super::inputs::offers(self.turn, self.round, self.previous.clone())
    }

    /// Tell the turn what the program said. A turn that has stopped
    /// listening is dropping this task.
    pub(super) fn hear(&self, heard: Heard) {
        let _ = self.heard.send(heard);
    }
}

/// What a program says while it works.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Heard {
    /// What the program works on, where it is not simply the person's plan,
    /// for the record of the request.
    WorksOn(String),
    /// The program's own conversation the work is part of.
    Conversation(String),
    /// The program has taken the prompt up, so that asking again would
    /// repeat it.
    TookUp,
    /// The program may have kept this message even if we never hear back.
    InputSent(uuid::Uuid),
    /// The program owns this prompt but reports no model receipt.
    InputSubmitted(swage_agent::request_input::InputOffer),
    /// The program recorded this input for its next model request.
    InputTaken(swage_agent::request_input::InputOffer),
    /// The program has a response to that request.
    InputsAnswered {
        request_id: String,
        sequence: usize,
        /// Whether all of it is there. One that has only begun can be cut
        /// off with nothing said.
        whole: bool,
    },
    /// The turn's own model has made a call, of whichever kind, whatever
    /// then becomes of it.
    Called,
    /// The model that answers from here on, and who it is reached through
    /// where the program says.
    Model {
        model: String,
        provider: Option<String>,
    },
    /// The next piece of the model's message `message`.
    Text {
        message: String,
        text: String,
    },
    Reasoning(String),
    /// One call of the model.
    ModelCall {
        /// What it took, or none where the program made at least one call and
        /// did not say.
        usage: Option<CallUsage>,
        /// Whether the call came to its end, so that `usage` is all it took
        /// and not only what was counted before it was cut short.
        finished: bool,
    },
    /// One finished call of the model by an agent the program started for the
    /// turn. What the program says the reply took leaves it out.
    AgentCall {
        /// The model that served it, where the program has named it.
        model: Option<String>,
        usage: Option<CallUsage>,
    },
    /// An agent the program started was cut off, and so can have made a call
    /// that the program never tells of.
    AgentCutOff,
    /// The program has begun something itself.
    Began(OwnCall),
    /// Something the program did itself, and `item` as the program tells it,
    /// for the record.
    Did {
        call: OwnCall,
        end: OwnCallEnd,
        item: Value,
    },
    /// Something else of the program's work, for the record alone: what kind
    /// of thing it is, and the thing as the program tells it.
    Noted {
        kind: String,
        item: Value,
    },
    /// Something of the program's work it does not tell, so that the turn's
    /// record lacks it: the name of what is missing, and why.
    Untold {
        what: &'static str,
        why: &'static str,
    },
}

/// The tokens one model call took, as the program reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct CallUsage {
    /// All of the prompt, what the maker's cache held included.
    pub(super) input: u32,
    pub(super) output: u32,
    pub(super) cache_read: Option<u32>,
    pub(super) cache_write: Option<u32>,
    /// Of `cache_write`, what is kept for the longer of the maker's two
    /// lifetimes, where the program tells the two apart.
    pub(super) cache_write_long: Option<u32>,
}

impl CallUsage {
    /// What this call and `other` took together.
    pub(super) fn and(self, other: Self) -> Self {
        let both = |one: Option<u32>, other: Option<u32>| match (one, other) {
            (None, None) => None,
            (one, other) => Some(
                one.unwrap_or_default()
                    .saturating_add(other.unwrap_or_default()),
            ),
        };
        Self {
            input: self.input.saturating_add(other.input),
            output: self.output.saturating_add(other.output),
            cache_read: both(self.cache_read, other.cache_read),
            cache_write: both(self.cache_write, other.cache_write),
            cache_write_long: both(self.cache_write_long, other.cache_write_long),
        }
    }

    pub(super) fn reported(self) -> TokenUsage {
        TokenUsage::new(self.input, self.output).with_cache(
            self.cache_read,
            self.cache_write,
            self.cache_write_long,
        )
    }
}

/// Why a program did not finish the work, in words for the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Failure {
    /// The program could not be started.
    NotStarted(String),
    /// Something the program needs could not be made ready for it, whether or
    /// not it is there to start.
    NotReady(String),
    /// Nobody is signed in to the program.
    SignedOut,
    /// The program would work on something other than the person's plan,
    /// which it names so.
    NotOnPlan(String),
    /// The program, or its maker's service, gave up.
    Failed(String),
}

impl Failure {
    pub(super) fn closed(running: &Running) -> Self {
        let errors = running.errors();
        Self::Failed(if errors.is_empty() {
            "it stopped before finishing".to_owned()
        } else {
            errors
        })
    }

    pub(super) fn broken(error: &std::io::Error) -> Self {
        Self::Failed(format!("it could not be spoken with: {error}"))
    }
}

/// Start `launch`, wording a missing program as one to install.
pub(super) fn start(
    launcher: &dyn Launcher,
    launch: super::process::Launch,
) -> Result<Running, Failure> {
    let command = launch.command.clone();
    launcher
        .launch(launch)
        .map_err(|error| Failure::NotStarted(format!("'{command}' could not be started: {error}")))
}

/// A count a program gives as a JSON number.
pub(super) fn count(from: &Value, key: &str) -> Option<u32> {
    from.get(key)?.as_u64()?.try_into().ok()
}
