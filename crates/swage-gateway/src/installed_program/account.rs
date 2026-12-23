//! What a maker's program says of itself between turns: whether someone is
//! signed in to it, and which models it offers them.
//!
//! The person signs in through the program, in a terminal. Swage asks the
//! program where that stands, as anyone at the terminal could, and never
//! opens what the program keeps of it.

use std::ffi::OsString;

use serde_json::Value;
use swage_config::ProviderEndpointConfig;
use swage_protocol::client::provider_signin::{
    ProviderAccount, ProviderSignInState, ProviderSignInStatus,
};
use swage_protocol::client::settings::DiscoveredModel;

use super::process::{Installed, Launch, Launcher};
use super::program::{Failure, Program, start};
use super::{antigravity, claude};

/// How long a program has to answer about itself.
const ANSWER_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);

/// What `provider` starts its program with.
pub(crate) fn command(program: Program, provider: &ProviderEndpointConfig) -> String {
    provider
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .unwrap_or(program.default_command())
        .to_owned()
}

/// What a person runs in a terminal to sign in to the program.
pub(super) fn sign_in_command(program: Program, command: &str) -> String {
    match program {
        Program::Antigravity => format!("{command} login"),
        Program::ClaudeCode => format!("{command} auth login"),
    }
}

pub(crate) async fn sign_in_state(
    program: Program,
    provider: &ProviderEndpointConfig,
) -> Result<ProviderSignInState, String> {
    state_from(&Installed, program, &command(program, provider)).await
}

async fn state_from(
    launcher: &dyn Launcher,
    program: Program,
    command: &str,
) -> Result<ProviderSignInState, String> {
    let args: &[&str] = match program {
        Program::Antigravity => &["login", "--status"],
        Program::ClaudeCode => &["auth", "status"],
    };
    let asked = async {
        let running = start(
            launcher,
            Launch {
                command: command.to_owned(),
                args: args.iter().map(OsString::from).collect(),
                environment: Vec::new(),
                directory: None,
            },
        )?;
        running
            .output()
            .await
            .map_err(|error| Failure::broken(&error))
    };
    let (output, errors) = answered(program, asked).await?;
    let email = match program {
        Program::Antigravity => {
            antigravity_account(&output).or_else(|| antigravity_account(&errors))
        }
        Program::ClaudeCode => claude_account(&output)?,
    };
    Ok(match email {
        Some(email) => ProviderSignInState {
            status: ProviderSignInStatus::SignedIn,
            account: Some(ProviderAccount { email, plan: None }),
        },
        None => ProviderSignInState {
            status: ProviderSignInStatus::SignedOut,
            account: None,
        },
    })
}

/// Who is signed in, and their address where the program gives one.
type SignedIn = Option<Option<String>>;

/// Read `Signed in as <address> (<how>).`
fn antigravity_account(output: &str) -> SignedIn {
    let who = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("Signed in"))?;
    Some(
        who.split_whitespace()
            .find(|word| word.contains('@'))
            .map(str::to_owned),
    )
}

fn claude_account(output: &str) -> Result<SignedIn, String> {
    let status: Value = serde_json::from_str(output)
        .map_err(|_| "Claude Code did not say whether someone is signed in to it".to_owned())?;
    Ok((status["loggedIn"] == true).then(|| status["email"].as_str().map(str::to_owned)))
}

/// Every model the program offers, with the levels each takes.
pub(crate) async fn models(
    program: Program,
    provider: &ProviderEndpointConfig,
) -> Result<Vec<DiscoveredModel>, String> {
    let command = command(program, provider);
    match program {
        Program::Antigravity => answered(program, antigravity::models(&Installed, &command)).await,
        Program::ClaudeCode => answered(program, claude::models(&Installed, &command)).await,
    }
}

async fn answered<T>(
    program: Program,
    asked: impl Future<Output = Result<T, Failure>>,
) -> Result<T, String> {
    let name = program.name();
    match tokio::time::timeout(ANSWER_LIMIT, asked).await {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(Failure::NotStarted(why))) => Err(format!(
            "{name} could not be started on the computer Swage runs on: {why}. Check that it is installed there"
        )),
        Ok(Err(Failure::SignedOut)) => Err(format!("{name} is not signed in")),
        Ok(Err(Failure::Failed(why))) => Err(format!("{name} did not answer: {why}")),
        Err(_) => Err(format!("{name} did not answer in time")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(email: &str) -> SignedIn {
        Some(Some(email.to_owned()))
    }

    #[test]
    fn a_program_s_own_answer_says_who_is_signed_in() {
        assert_eq!(
            antigravity_account("Signed in as someone@example.com (Google AI Pro).\n"),
            at("someone@example.com")
        );
        assert_eq!(antigravity_account("Not signed in.\n"), None);
        assert_eq!(
            claude_account(r#"{"loggedIn": true, "email": "someone@example.com"}"#),
            Ok(at("someone@example.com"))
        );
        assert_eq!(claude_account(r#"{"loggedIn": true}"#), Ok(Some(None)));
        assert_eq!(claude_account(r#"{"loggedIn": false}"#), Ok(None));
        assert!(claude_account("command not known").is_err());
    }

    #[test]
    fn the_command_to_sign_in_starts_the_program_the_provider_names() {
        let named = |command: Option<&str>| ProviderEndpointConfig {
            command: command.map(str::to_owned),
            ..Default::default()
        };
        let program = Program::ClaudeCode;
        assert_eq!(command(program, &named(None)), "claude");
        assert_eq!(command(program, &named(Some(" "))), "claude");
        let own = command(program, &named(Some("/opt/claude")));
        assert_eq!(sign_in_command(program, &own), "/opt/claude auth login");
    }
}
