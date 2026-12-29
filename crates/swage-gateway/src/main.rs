//! Combined binary entry point for the `swage` platform.
//!
//! Dispatches either to the embedded gateway server (when `--server-mode` is
//! set) or to the appropriate CLI handler for gateway lifecycle management and
//! shell completions.

use async_trait::async_trait;
use clap::{CommandFactory, Parser};
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_gateway::cli::{Cli, Command, GatewayCommand};
use swage_gateway::self_restart::{RunEnd, StartedAs};
use swage_gateway::tool::{
    file_edit::FileEditTool,
    file_read::FileReadTool,
    file_write::FileWriteTool,
    shell::{ShellEnvironment, ShellTool},
};
use swage_tool::context::ToolContext;
use swage_tool::tool::Tool;

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Repeat the given parameters back unchanged."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        Ok(params)
    }
}

struct EnvReadTool;

#[async_trait]
impl Tool for EnvReadTool {
    fn name(&self) -> &str {
        "env_read"
    }

    fn description(&self) -> &str {
        "Read one environment variable by name, returning null when it is unset."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" }
            },
            "required": ["name"]
        })
    }

    async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let name = params["name"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: "Missing required argument: name".to_owned(),
            })?;

        Ok(std::env::var(name)
            .ok()
            .map(Value::String)
            .unwrap_or(Value::Null))
    }
}

fn build_sandbox_agent_tools(config: Option<&swage_sandbox::SandboxConfig>) -> Vec<Box<dyn Tool>> {
    let defaults = swage_config::ToolConfig::default();
    let settings = config
        .and_then(|config| config.tool_runtime.as_ref())
        .unwrap_or(&defaults);
    let max_output_bytes = settings.max_output_bytes;

    vec![
        Box::new(EchoTool),
        Box::new(EnvReadTool),
        Box::new(ShellTool::new(settings, ShellEnvironment::Inherited)),
        Box::new(FileReadTool { max_output_bytes }),
        Box::new(FileEditTool),
        Box::new(FileWriteTool),
    ]
}

fn main() -> std::process::ExitCode {
    // Before anything of Swage's own is set up: the search is a program like
    // any other to whoever runs it.
    if swage_gateway::programs::is_search(&std::env::args_os().collect::<Vec<_>>()) {
        return search();
    }
    run_swage();
    std::process::ExitCode::SUCCESS
}

/// Run as ripgrep, within the limits this process was started with.
fn search() -> std::process::ExitCode {
    match swage_sandbox::HeldSearch::of_this_process() {
        Ok(None) => ripgrep::main(),
        Ok(Some(held)) => {
            let reads = held.clone();
            ripgrep::main_held(move |path| held.lists(path), move |path| reads.reads(path))
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::from(2)
        }
    }
}

fn run_swage() {
    // A process of the sandbox's confines itself while this is its only
    // thread, so everything it goes on to start is confined with it.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == swage_sandbox::SANDBOX_EXEC_FLAG || arg == "--sandbox-mode")
        && let Err(error) = swage_sandbox::confine_process()
    {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
    // SAFETY: this is process entry, before the Tokio runtime starts threads.
    let inherited = unsafe {
        swage_gateway::data_root_hold::DataRootHold::take_inherited(
            &swage_config::discovery::effective_root_path(),
        )
    };
    let mut root_hold = match inherited.transpose() {
        Ok(hold) => hold,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = swage_outbound_tls::install() {
        eprintln!("swage: {error}");
        std::process::exit(1);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build Tokio runtime");
    let mut restart = None;
    let gateway_exit = runtime.block_on(run(&mut root_hold, &mut restart));
    // Runtime shutdown joins blocking work and drops remaining async tasks
    // before the next process is allowed to open this root.
    drop(runtime);
    if let (Some((started_as, port)), Some(hold)) = (restart, root_hold.take()) {
        eprintln!("{}", started_as.replace_process(port, hold));
        std::process::exit(1);
    }
    drop(root_hold);
    if let Some(code) = gateway_exit {
        std::process::exit(code);
    }
}

/// Run what the command line asks for and give the exit code, or, in
/// `restart`, how to run a gateway that ended to be started again and the port
/// it served on.
async fn run(
    root_hold: &mut Option<swage_gateway::data_root_hold::DataRootHold>,
    restart: &mut Option<(StartedAs, u16)>,
) -> Option<i32> {
    let args: Vec<_> = std::env::args_os().collect();
    if args
        .get(1)
        .is_some_and(|arg| arg == swage_sandbox::SANDBOX_EXEC_FLAG)
    {
        match swage_sandbox::run_sandboxed_command(args[2..].to_vec()).await {
            Ok(code) => return Some(code),
            Err(error) => {
                eprintln!("{error}");
                return Some(1);
            }
        }
    }
    // A program an agent runs asks for a stored login by a command of its
    // own name, which is this binary.
    if swage_gateway::login::is_invocation(&args) {
        return Some(swage_gateway::login::run_program(&args[1..]).await);
    }
    // Git calls its SSH signing program with ssh-keygen's arguments; the
    // binary recognises that shape by the leading `-Y`.
    if swage_gateway::git_signer::is_signing_invocation(&args) {
        match swage_gateway::git_signer::run_signer(&args[1..]).await {
            Ok(code) => return Some(code),
            Err(error) => {
                eprintln!("swage: commit not signed: {error}");
                return Some(1);
            }
        }
    }
    if args.get(1).is_some_and(|arg| arg == "git-credential") {
        if let Err(error) = swage_gateway::git_credential::run_helper(
            args.get(2).and_then(|arg| arg.to_str()).unwrap_or(""),
        )
        .await
        {
            eprintln!("{error}");
            return Some(1);
        }
        return None;
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            return Some(code);
        }
    };

    if cli.sandbox_mode {
        let result = async {
            let config = swage_sandbox::child_sandbox_config_from_env()?;
            swage_sandbox::run_agent_loop(build_sandbox_agent_tools(config.as_ref())).await
        }
        .await;
        if let Err(error) = result {
            eprintln!("Error: {error}");
            return Some(1);
        }
        return None;
    }

    // --server-mode is set when we re-exec ourselves as a background daemon.
    // Skip all CLI dispatch and run the gateway directly.
    if cli.server_mode {
        let (port, host, log) = match &cli.command {
            Some(Command::Gateway(args)) => match &args.command {
                GatewayCommand::Start(start_args) => (
                    start_args.port,
                    start_args.host.clone(),
                    start_args.log_file.as_deref().map(std::path::PathBuf::from),
                ),
                _ => (None, None, None),
            },
            _ => (None, None, None),
        };
        let started_as = match StartedAs::of_this_process() {
            Ok(started_as) => started_as,
            Err(error) => {
                eprintln!("Cannot locate the Swage executable: {error}");
                return Some(1);
            }
        };
        let ended =
            swage_gateway::startup::run_gateway(port, host, log, &started_as, root_hold).await;
        return Some(match ended {
            Ok(RunEnd::Stopped) => 0,
            Ok(RunEnd::ToRestart { port }) => {
                *restart = Some((started_as, port));
                0
            }
            Err(error) => {
                eprintln!("{error}");
                1
            }
        });
    }

    let result = match cli.command {
        Some(Command::Run(run_args)) => swage_gateway::cli::run::run(&run_args).await,
        Some(Command::Gateway(args)) => match args.command {
            GatewayCommand::SetDefaults(install_args) => {
                swage_gateway::cli::install::install(&install_args).await
            }
            GatewayCommand::ClearDefaults(uninstall_args) => {
                swage_gateway::cli::install::uninstall(&uninstall_args).await
            }
            GatewayCommand::Start(start_args) => swage_gateway::cli::start::run(&start_args).await,
            GatewayCommand::Restart(restart_args) => {
                swage_gateway::cli::restart::run(&restart_args).await
            }
            GatewayCommand::Stop(stop_args) => swage_gateway::cli::stop::run(&stop_args).await,
            GatewayCommand::Status => swage_gateway::cli::status::run().await,
            GatewayCommand::Pair => swage_gateway::cli::pair::run().await,
        },
        Some(Command::Device(args)) => match args.command {
            swage_gateway::cli::device::DeviceCommand::Connect(connect_args) => {
                swage_gateway::cli::device::connect(&connect_args).await
            }
        },
        Some(Command::GenerateCompletion(comp_args)) => {
            swage_gateway::cli::completions::run(&comp_args);
            Ok(())
        }
        None => {
            // No subcommand — print help and exit 0.
            Cli::command().print_help().ok();
            println!();
            return None;
        }
    };

    Some(to_exit_code(result))
}

/// Map a handler result to a process exit code.
///
/// `Ok(())` → 0 (success). Any error → prints the message to stderr and
/// returns 1 (generic failure), so the shell receives a non-zero status.
fn to_exit_code(result: Result<(), swage_client::error::ClientError>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use swage_gateway::cli::{Cli, Command, GatewayCommand};

    #[test]
    fn success_result_maps_to_exit_zero() {
        assert_eq!(super::to_exit_code(Ok(())), 0);
    }

    #[test]
    fn error_result_maps_to_nonzero_exit() {
        let err: Result<(), swage_client::error::ClientError> =
            Err(swage_client::error::ClientError::GatewayNotRunning {
                reason: "test".to_string(),
            });
        assert_ne!(super::to_exit_code(err), 0);
    }

    #[test]
    fn help_flag_produces_parse_error_with_help_kind() {
        let err = Cli::try_parse_from(["swage", "--help"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn server_mode_flag_is_accepted() {
        let cli = Cli::try_parse_from(["swage", "--server-mode"]).unwrap();
        assert!(cli.server_mode);
        assert!(cli.command.is_none());
    }

    #[test]
    fn sandbox_mode_flag_is_accepted() {
        let cli = Cli::try_parse_from(["swage", "--sandbox-mode"]).unwrap();
        assert!(cli.sandbox_mode);
        assert!(cli.command.is_none());
    }

    #[test]
    fn sandbox_agent_registers_workspace_tools() {
        let tools = super::build_sandbox_agent_tools(None);
        let names: std::collections::HashSet<_> = tools.iter().map(|tool| tool.name()).collect();

        for name in ["shell", "file_edit", "file_read", "file_write"] {
            assert!(names.contains(name), "sandbox agent must register {name}");
        }
        assert!(
            !names.contains("memory"),
            "shared memory lives in the session's scope on the gateway host, not in the sandbox"
        );
    }

    #[test]
    fn server_mode_accepts_embedded_gateway_start_args() {
        let cli = Cli::try_parse_from([
            "swage",
            "--server-mode",
            "gateway",
            "start",
            "--port",
            "8080",
            "--host",
            "0.0.0.0",
        ])
        .unwrap();
        assert!(cli.server_mode);

        let Some(Command::Gateway(gw)) = cli.command else {
            panic!("expected Gateway command");
        };
        let GatewayCommand::Start(args) = gw.command else {
            panic!("expected Start subcommand");
        };
        assert_eq!(args.port, Some(8080));
        assert_eq!(args.host.as_deref(), Some("0.0.0.0"));
    }

    #[test]
    fn gateway_start_dispatches_to_correct_variant() {
        let cli = Cli::try_parse_from(["swage", "gateway", "start"]).unwrap();
        assert!(!cli.server_mode);
        let Some(Command::Gateway(gw)) = cli.command else {
            panic!("expected Gateway command");
        };
        assert!(matches!(gw.command, GatewayCommand::Start(_)));
    }

    #[test]
    fn gateway_stop_dispatches_to_correct_variant() {
        let cli = Cli::try_parse_from(["swage", "gateway", "stop"]).unwrap();
        let Some(Command::Gateway(gw)) = cli.command else {
            panic!("expected Gateway command");
        };
        assert!(matches!(gw.command, GatewayCommand::Stop(_)));
    }

    #[test]
    fn gateway_status_dispatches_to_correct_variant() {
        let cli = Cli::try_parse_from(["swage", "gateway", "status"]).unwrap();
        let Some(Command::Gateway(gw)) = cli.command else {
            panic!("expected Gateway command");
        };
        assert!(matches!(gw.command, GatewayCommand::Status));
    }

    #[test]
    fn completions_dispatches_to_correct_variant() {
        let cli = Cli::try_parse_from(["swage", "generate-completion", "bash"]).unwrap();
        assert!(matches!(cli.command, Some(Command::GenerateCompletion(_))));
    }

    #[test]
    fn no_subcommand_produces_none_command() {
        let cli = Cli::try_parse_from(["swage"]).unwrap();
        assert!(cli.command.is_none());
        assert!(!cli.server_mode);
    }
}
