//! The makers' programs a turn can run in, and what a turn asks of one.
//!
//! A program is handed one prompt and works on it to the end: its own agent
//! calls its maker's model as often as it needs, on the sign-in the program
//! holds. Each program has a driver that speaks its protocol
//! ([`super::claude`], [`super::antigravity`]); everything else about the
//! turn is the same whichever it is.

use std::path::{Path, PathBuf};

use serde_json::Value;
use swage_config::Protocol;
use swage_core::Effort;
use tokio::sync::mpsc;

use super::link::ToolLink;
use super::process::{Launcher, Running};
use super::requests::Asked;
use super::{account, antigravity, claude};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Program {
    Antigravity,
    ClaudeCode,
}

impl Program {
    /// The program a provider of `protocol` runs its turns in, where this
    /// module runs them.
    pub(crate) fn of(protocol: &Protocol) -> Option<Self> {
        match protocol {
            Protocol::Antigravity => Some(Self::Antigravity),
            Protocol::ClaudeSubscription => Some(Self::ClaudeCode),
            Protocol::OpenAi
            | Protocol::OpenAiResponses
            | Protocol::Anthropic
            | Protocol::Google
            | Protocol::OpenRouter
            | Protocol::Codex
            | Protocol::Plugin => None,
        }
    }

    /// What the program is installed as.
    pub(crate) fn default_command(self) -> &'static str {
        match self {
            Self::Antigravity => "agy",
            Self::ClaudeCode => "claude",
        }
    }

    /// What a person knows the program by.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::ClaudeCode => "Claude Code",
        }
    }

    /// Who the program's models are reached through, as the record names it.
    pub(crate) fn maker(self) -> &'static str {
        match self {
            Self::Antigravity => "google",
            Self::ClaudeCode => "anthropic",
        }
    }

    /// Who a person signs in to the program as for its turns to run on
    /// their plan.
    pub(super) fn plan(self) -> &'static str {
        match self {
            Self::Antigravity => "Google account",
            Self::ClaudeCode => "Claude subscription",
        }
    }

    pub(super) async fn run(self, task: &Task<'_>) -> Result<(), Failure> {
        account::ensure_on_plan(self, task).await?;
        match self {
            Self::Antigravity => antigravity::run(task).await,
            Self::ClaudeCode => claude::run(task).await,
        }
    }
}

/// One prompt for a program to work on.
pub(super) struct Task<'a> {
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
    /// The program's own conversation to go on with; a new one without.
    pub(super) conversation: Option<&'a str>,
    pub(super) link: &'a ToolLink,
    pub(super) asks: mpsc::UnboundedSender<Asked>,
    pub(super) heard: mpsc::UnboundedSender<Heard>,
}

impl Task<'_> {
    /// Tell the turn what the program said. A turn that has stopped
    /// listening is dropping this task.
    pub(super) fn hear(&self, heard: Heard) {
        let _ = self.heard.send(heard);
    }
}

/// What a program says while it works.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Heard {
    /// The program's own conversation the work is part of.
    Conversation(String),
    /// The model that answers from here on.
    Model(String),
    /// The next piece of the model's message `message`.
    Text {
        message: String,
        text: String,
    },
    Reasoning(String),
    /// One call of the model.
    ModelCall {
        usage: CallUsage,
        /// Whether the call came to its end, so that `usage` is all it took
        /// and not only what was counted before it was cut short.
        finished: bool,
    },
    /// Something the program did itself, for the record.
    Did(Value),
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

/// Why a program did not finish the work, in words for the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Failure {
    /// The program could not be started.
    NotStarted(String),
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
