//! What a maker's program says of itself between turns: whether someone is
//! signed in to it, and which models it offers them.
//!
//! The person signs in through the program, in a terminal, or for Codex from
//! Settings, which has the program do it ([`super::codex`]). Swage asks the
//! program where that stands, as anyone at the terminal could. Swage reads
//! the tokens Codex keeps on disk to hide them from output and records.

use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use swage_config::ProviderEndpointConfig;
use swage_protocol::client::provider_signin::{
    ProviderAccount, ProviderAccountKind, ProviderSignInState, ProviderSignInStatus,
};
use swage_protocol::client::settings::DiscoveredModel;

use super::process::{Launch, Launcher};
use super::program::{Failure, Heard, Program, Task, start};
use super::{antigravity, claude, codex};
use crate::state::AppState;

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

/// What a person does to sign in to the program, as an instruction that a
/// full stop, or what to do next, can follow.
pub(super) fn how_to_sign_in(program: Program, command: &str) -> String {
    let in_a_terminal =
        |login: &str| format!("Run `{command} {login}` in a terminal on that computer to sign in");
    match program {
        Program::Antigravity => in_a_terminal("login"),
        Program::ClaudeCode => in_a_terminal("auth login"),
        Program::Codex => "Open Settings, then Providers, to sign in".to_owned(),
    }
}

/// Whether `provider` may run its program on whatever that is set up with.
pub(crate) fn on_own_setup(program: Program, provider: &ProviderEndpointConfig) -> bool {
    provider.program_setup && program.may_use_own_setup()
}

pub(crate) async fn sign_in_state(
    state: &AppState,
    program: Program,
    provider: &ProviderEndpointConfig,
) -> Result<ProviderSignInState, String> {
    if program == Program::Codex {
        return codex::sign_in_state(state).await;
    }
    state_from(
        state.installed_programs.as_ref(),
        program,
        &command(program, provider),
        on_own_setup(program, provider),
    )
    .await
    .map_err(|why| without_keys(state, why))
}

/// `why` with no key in it: whoever the program calls can repeat one it was
/// handed.
pub(super) fn without_keys(state: &AppState, mut why: String) -> String {
    state.storage.registered_secret_values().mask(&mut why);
    why
}

async fn state_from(
    launcher: &dyn Launcher,
    program: Program,
    command: &str,
    on_own_setup: bool,
) -> Result<ProviderSignInState, String> {
    let asked = sign_in(launcher, program, command, None, on_own_setup);
    let (status, account) = match answered(program, asked).await? {
        SignIn::OnPlan { email } => (
            ProviderSignInStatus::SignedIn,
            Some(ProviderAccount {
                kind: match program {
                    // Google bills one by its plan or by use, and the program
                    // does not say which.
                    Program::Antigravity => ProviderAccountKind::Account,
                    Program::ClaudeCode | Program::Codex => ProviderAccountKind::Subscription,
                },
                email,
                plan: None,
                named: None,
            }),
        ),
        SignIn::NotOnPlan { how } => (
            if on_own_setup {
                ProviderSignInStatus::SignedIn
            } else {
                ProviderSignInStatus::NotOnPlan
            },
            Some(ProviderAccount {
                kind: ProviderAccountKind::OwnSetup,
                email: None,
                plan: None,
                named: Some(how),
            }),
        ),
        SignIn::None => (ProviderSignInStatus::SignedOut, None),
    };
    Ok(ProviderSignInState { status, account })
}

/// Stop a turn that would not run on the person's plan. A program works on
/// whatever it is set up with, a key or a cloud account included, and says
/// nothing of it while it works, so only its word that it is on the plan
/// lets the turn go on, or the person's that it may work on whatever that is
/// (`on_own_setup`), which the turn's record then names. Gives whether it is
/// on the plan.
pub(super) async fn ensure_allowed(
    program: Program,
    task: &Task<'_>,
    on_own_setup: bool,
) -> Result<bool, Failure> {
    let asked = sign_in(
        task.launcher,
        program,
        task.command,
        Some(task.directory),
        on_own_setup,
    );
    match tokio::time::timeout(ANSWER_LIMIT, asked).await {
        Ok(Ok(SignIn::NotOnPlan { how })) if on_own_setup => {
            task.hear(Heard::WorksOn(how));
            Ok(false)
        }
        Ok(Ok(SignIn::NotOnPlan { how })) => Err(Failure::NotOnPlan(how)),
        Ok(Ok(SignIn::OnPlan { .. })) => Ok(true),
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
    /// The person's own account, with their address where the program gives
    /// it.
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
    on_own_setup: bool,
) -> Result<SignIn, Failure> {
    let setup = match program {
        Program::ClaudeCode => claude::OwnSetup::if_allowed(launcher, on_own_setup).await?,
        Program::Antigravity | Program::Codex => None,
    };
    let environment = match program {
        Program::ClaudeCode => claude::folder_moved(launcher),
        Program::Antigravity | Program::Codex => Vec::new(),
    };
    let args: Vec<OsString> = match program {
        // Codex answers over the connection its turns run on.
        Program::Codex => return Err(unclear()),
        Program::Antigravity => ["login", "--status"].map(Into::into).into(),
        Program::ClaudeCode => {
            let mut args = claude::settings_read(setup.as_ref());
            args.extend(["auth", "status"].map(Into::into));
            args
        }
    };
    let running = start(
        launcher,
        Launch {
            command: command.to_owned(),
            args,
            environment,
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
        Program::Codex => Err(unclear()),
    }?;
    // A program may end with an error to say that nobody is signed in, and
    // not where somebody is, on whatever account.
    if sign_in != SignIn::None && !output.succeeded {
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
    // A token it was given, which is how a gateway is most often signed in
    // to. The program does not say where it sends it.
    let how = match how {
        "oauth_token" => "a token it was given (oauth_token)",
        how => how,
    };
    Ok(SignIn::NotOnPlan {
        how: how.to_owned(),
    })
}

/// Every model the program offers, with the levels each takes.
pub(crate) async fn models(
    state: &AppState,
    program: Program,
    provider: &ProviderEndpointConfig,
) -> Result<Vec<DiscoveredModel>, String> {
    let command = command(program, provider);
    let launcher = state.installed_programs.as_ref();
    let listed = match program {
        Program::Antigravity => answered(program, antigravity::models(launcher, &command)).await,
        Program::ClaudeCode => {
            let on_own_setup = on_own_setup(program, provider);
            answered(program, claude::models(launcher, &command, on_own_setup)).await
        }
        Program::Codex => codex::models(state).await,
    };
    listed.map_err(|why| without_keys(state, why))
}

async fn answered<T>(
    program: Program,
    asked: impl Future<Output = Result<T, Failure>>,
) -> Result<T, String> {
    match tokio::time::timeout(ANSWER_LIMIT, asked).await {
        Ok(answer) => answer.map_err(|failure| unanswered(program, failure)),
        Err(_) => Err(format!("{} did not answer in time", program.name())),
    }
}

/// Why the program did not answer what the person asked of it outside a turn.
pub(super) fn unanswered(program: Program, failure: Failure) -> String {
    let name = program.name();
    match failure {
        Failure::NotStarted(why) => format!(
            "{name} could not be started on the computer Swage runs on: {why}. Check that it is installed there"
        ),
        Failure::NotReady(why) => format!("Swage could not set {name} up: {why}"),
        Failure::SignedOut => format!("{name} is not signed in"),
        Failure::NotOnPlan(how) => format!(
            "{name} is signed in with '{how}' and not with your {}",
            program.plan()
        ),
        Failure::Failed(why) => format!("{name} did not answer: {why}"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::process::Installed;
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
            not_on_plan("a token it was given (oauth_token)")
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
            let launcher = ThroughAShell::keeping_files_in(folder.path());
            let state = state_from(&launcher, Program::Antigravity, command, false).await;
            assert_eq!(state.is_ok(), taken, "exit {exit}");
        }
    }

    /// A check that fails says nothing of an account the person let the
    /// program work on, any more than of their plan.
    #[tokio::test]
    async fn a_failed_check_gives_no_turn_to_a_program_on_its_own_setup() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("claude");
        for (exit, taken) in [(0, true), (1, false)] {
            let said = r#"{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"firstParty"}"#;
            std::fs::write(&program, format!("echo '{said}'\nexit {exit}\n")).unwrap();
            let launcher = ThroughAShell::keeping_files_in(folder.path());
            let command = program.to_str().unwrap();
            let state = state_from(&launcher, Program::ClaudeCode, command, true).await;
            assert_eq!(state.is_ok(), taken, "exit {exit}");
        }
    }

    #[tokio::test]
    async fn a_program_set_up_another_way_is_signed_in_once_the_person_says_it_may_be_used() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("claude");
        // Answers as a gateway's token does, and says whether it was given
        // settings.
        std::fs::write(
            &program,
            r#"[ "$3" = "--settings" ] && [ -s "$4" ] && source=settings || source=a_launcher
echo "{\"loggedIn\":true,\"authMethod\":\"$source\",\"apiProvider\":\"firstParty\"}"
"#,
        )
        .unwrap();
        for (on_own_setup, status, named) in [
            (false, ProviderSignInStatus::NotOnPlan, "a_launcher"),
            (true, ProviderSignInStatus::SignedIn, "settings"),
        ] {
            let state = state_from(
                &ThroughAShell::keeping_files_in(folder.path()),
                Program::ClaudeCode,
                program.to_str().unwrap(),
                on_own_setup,
            )
            .await
            .unwrap();
            assert_eq!(state.status, status);
            let account = state.account.unwrap();
            assert_eq!(account.kind, ProviderAccountKind::OwnSetup);
            assert_eq!(account.named.as_deref(), Some(named));
        }
    }

    /// Runs a script as [`Installed`] would, without executing its file: one
    /// just written may be open in another test's child, and the system then
    /// refuses to run it.
    struct ThroughAShell(Installed);

    impl ThroughAShell {
        fn keeping_files_in(folder: &Path) -> Self {
            Self(Installed::new(folder.to_owned(), Default::default()))
        }
    }

    impl Launcher for ThroughAShell {
        fn launch(&self, mut launch: Launch) -> std::io::Result<super::super::process::Running> {
            launch.args.insert(0, launch.command.into());
            launch.command = "sh".to_owned();
            self.0.launch(launch)
        }

        fn variable(&self, _: &str) -> Option<OsString> {
            None
        }

        fn folder(&self) -> std::io::Result<tempfile::TempDir> {
            self.0.folder()
        }

        fn conceal(&self, value: &str) {
            self.0.conceal(value);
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
        assert!(how_to_sign_in(program, &own).contains("`/opt/claude auth login`"));
    }
}
