//! What a maker's program says of itself between turns: whether someone is
//! signed in to it, and which models it offers them.
//!
//! The person signs in through the program, in a terminal. Swage asks the
//! program where that stands, as anyone at the terminal could, and never
//! opens what the program keeps of it.

use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use swage_config::ProviderEndpointConfig;
use swage_protocol::client::provider_signin::{
    ProviderAccount, ProviderSignInState, ProviderSignInStatus,
};
use swage_protocol::client::settings::DiscoveredModel;

use super::process::{Installed, Launch, Launcher};
use super::program::{Failure, Program, Task, start};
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
    let (status, email) = match answered(program, sign_in(launcher, program, command, None)).await?
    {
        SignIn::OnPlan { email } => (ProviderSignInStatus::SignedIn, Some(email)),
        SignIn::NotOnPlan { .. } => (ProviderSignInStatus::NotOnPlan, None),
        SignIn::None => (ProviderSignInStatus::SignedOut, None),
    };
    Ok(ProviderSignInState {
        status,
        account: email.map(|email| ProviderAccount { email, plan: None }),
    })
}

/// Stop a turn that would not run on the person's plan. A program works on
/// whatever it is set up with, a key or a cloud account included, and says
/// nothing of it while it works, so only its word that it is on the plan
/// lets the turn go on.
pub(super) async fn ensure_on_plan(program: Program, task: &Task<'_>) -> Result<(), Failure> {
    let asked = sign_in(task.launcher, program, task.command, Some(task.directory));
    match tokio::time::timeout(ANSWER_LIMIT, asked).await {
        Ok(Ok(SignIn::NotOnPlan { how })) => Err(Failure::NotOnPlan(how)),
        Ok(Ok(SignIn::OnPlan { .. })) => Ok(()),
        Ok(Ok(SignIn::None)) => Err(Failure::SignedOut),
        Ok(Err(failure)) => Err(failure),
        Err(_) => Err(Failure::Failed(
            "it did not say in time who is signed in to it".to_owned(),
        )),
    }
}

/// What a program works on.
#[derive(Debug, PartialEq, Eq)]
enum SignIn {
    /// The person's own plan, with their address where the program gives it.
    OnPlan {
        email: Option<String>,
    },
    /// Something billed another way, as the program names it.
    NotOnPlan {
        how: String,
    },
    None,
}

/// Ask the program what it works on, set up as it is for a turn: which
/// settings it reads and where it is started can each decide the answer.
async fn sign_in(
    launcher: &dyn Launcher,
    program: Program,
    command: &str,
    directory: Option<&Path>,
) -> Result<SignIn, Failure> {
    let args: Vec<OsString> = match program {
        Program::Antigravity => ["login", "--status"].map(Into::into).into(),
        Program::ClaudeCode => claude::NO_SETTINGS
            .iter()
            .chain(&["auth", "status"])
            .map(Into::into)
            .collect(),
    };
    let running = start(
        launcher,
        Launch {
            command: command.to_owned(),
            args,
            environment: Vec::new(),
            directory: directory.map(Path::to_owned),
        },
    )?;
    let output = running
        .output()
        .await
        .map_err(|error| Failure::broken(&error))?;
    let sign_in = match program {
        Program::Antigravity => antigravity_sign_in(&format!("{}\n{}", output.text, output.errors)),
        Program::ClaudeCode => claude_sign_in(&output.text),
    }?;
    // A program may end with an error to say that nobody is signed in, and
    // not where somebody is.
    if matches!(sign_in, SignIn::OnPlan { .. }) && !output.succeeded {
        return Err(unclear());
    }
    Ok(sign_in)
}

fn unclear() -> Failure {
    Failure::Failed("it did not say whether someone is signed in to it".to_owned())
}

/// Read `Signed in as <address> (Google OAuth).`, which the program words
/// otherwise where it works on a key, a gateway or a cloud account.
fn antigravity_sign_in(output: &str) -> Result<SignIn, Failure> {
    let Some(who) = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("Signed in "))
    else {
        return output
            .to_ascii_lowercase()
            .contains("not signed in")
            .then_some(SignIn::None)
            .ok_or_else(unclear);
    };
    let who = who.trim_end_matches('.');
    Ok(
        match who
            .strip_prefix("as ")
            .and_then(|who| who.strip_suffix("(Google OAuth)"))
        {
            Some(email) => SignIn::OnPlan {
                email: Some(email.trim().to_owned()).filter(|email| !email.is_empty()),
            },
            None => SignIn::NotOnPlan {
                how: who.strip_prefix("via ").unwrap_or(who).to_owned(),
            },
        },
    )
}

/// Only a sign-in with a Claude account is named `claude.ai`. A key, a token
/// in the environment, a Console account and a cloud provider are each
/// signed in too, as the program tells it.
fn claude_sign_in(output: &str) -> Result<SignIn, Failure> {
    let status: Value = serde_json::from_str(output).map_err(|_| unclear())?;
    if !status["loggedIn"].as_bool().ok_or_else(unclear)? {
        return Ok(SignIn::None);
    }
    let service = status["apiProvider"].as_str();
    let method = status["authMethod"].as_str();
    if method == Some("claude.ai") && service == Some("firstParty") {
        return Ok(SignIn::OnPlan {
            email: status["email"].as_str().map(str::to_owned),
        });
    }
    let how = status["apiKeySource"]
        .as_str()
        .or(service.filter(|service| *service != "firstParty"))
        .or(method)
        .unwrap_or("a sign-in it does not name");
    Ok(SignIn::NotOnPlan {
        how: how.to_owned(),
    })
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
        Ok(Err(Failure::NotOnPlan(how))) => Err(format!(
            "{name} is signed in with '{how}' and not with your {}",
            program.plan()
        )),
        Ok(Err(Failure::Failed(why))) => Err(format!("{name} did not answer: {why}")),
        Err(_) => Err(format!("{name} did not answer in time")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn on_plan(email: Option<&str>) -> SignIn {
        SignIn::OnPlan {
            email: email.map(str::to_owned),
        }
    }

    fn not_on_plan(how: &str) -> SignIn {
        SignIn::NotOnPlan {
            how: how.to_owned(),
        }
    }

    #[test]
    fn antigravity_is_on_the_plan_only_with_a_google_sign_in() {
        for (said, sign_in) in [
            (
                "Signed in as someone@example.com (Google OAuth).\n",
                on_plan(Some("someone@example.com")),
            ),
            (
                "Signed in via Gemini API key (GEMINI_API_KEY).\n",
                not_on_plan("Gemini API key (GEMINI_API_KEY)"),
            ),
            (
                "Signed in via Enterprise LLM Gateway (https://gateway.example).\n",
                not_on_plan("Enterprise LLM Gateway (https://gateway.example)"),
            ),
            (
                "Signed in as someone@example.com (Application Default Credentials).\n",
                not_on_plan("as someone@example.com (Application Default Credentials)"),
            ),
            (
                "Error: not signed in; run 'agy login' to sign in\n",
                SignIn::None,
            ),
        ] {
            assert_eq!(antigravity_sign_in(said).unwrap(), sign_in, "{said}");
        }
        for said in ["", "Error: the keyring could not be opened\n"] {
            assert!(antigravity_sign_in(said).is_err(), "{said}");
        }
    }

    #[test]
    fn claude_code_is_on_the_plan_only_with_a_claude_account() {
        let read = |said: Value| claude_sign_in(&said.to_string()).unwrap();
        let said = |method: &str, service: &str| json!({ "loggedIn": true, "authMethod": method, "apiProvider": service });
        let with = |mut said: Value, name: &str, value: &str| {
            said[name] = value.into();
            said
        };
        let plan = said("claude.ai", "firstParty");
        assert_eq!(read(plan.clone()), on_plan(None));
        assert_eq!(
            read(with(plan, "email", "someone@example.com")),
            on_plan(Some("someone@example.com"))
        );
        // A key in the environment, and one a Console sign-in left.
        for source in ["ANTHROPIC_API_KEY", "/login managed key"] {
            let key = with(said("api_key", "firstParty"), "apiKeySource", source);
            assert_eq!(read(key), not_on_plan(source));
        }
        assert_eq!(
            read(said("oauth_token", "firstParty")),
            not_on_plan("oauth_token")
        );
        for service in ["bedrock", "vertex", "foundry", "mantle"] {
            for method in ["third_party", "claude.ai"] {
                assert_eq!(read(said(method, service)), not_on_plan(service));
            }
        }
        assert!(matches!(
            read(json!({ "loggedIn": true, "authMethod": "claude.ai" })),
            SignIn::NotOnPlan { .. }
        ));
        assert!(matches!(
            read(json!({ "loggedIn": true })),
            SignIn::NotOnPlan { .. }
        ));
        assert_eq!(
            read(json!({ "loggedIn": false, "authMethod": "none" })),
            SignIn::None
        );
        for said in ["", "command not known", "{}"] {
            assert!(claude_sign_in(said).is_err(), "{said}");
        }
    }

    #[tokio::test]
    async fn a_program_that_fails_is_not_taken_at_its_word_on_the_plan() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("agy");
        for (exit, taken) in [(0, true), (1, false)] {
            let script =
                format!("echo 'Signed in as someone@example.com (Google OAuth).'\nexit {exit}\n");
            std::fs::write(&program, script).unwrap();
            let command = program.to_str().unwrap();
            let state = state_from(&ThroughAShell, Program::Antigravity, command).await;
            assert_eq!(state.is_ok(), taken, "exit {exit}");
        }
    }

    /// Runs a script as [`Installed`] would, without executing its file: one
    /// just written may be open in another test's child, and the system then
    /// refuses to run it.
    struct ThroughAShell;

    impl Launcher for ThroughAShell {
        fn launch(&self, mut launch: Launch) -> std::io::Result<super::super::process::Running> {
            launch.args.insert(0, launch.command.into());
            launch.command = "sh".to_owned();
            Installed.launch(launch)
        }

        fn home(&self) -> Option<std::path::PathBuf> {
            None
        }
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
