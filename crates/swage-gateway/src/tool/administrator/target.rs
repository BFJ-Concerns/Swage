//! Run the same fixed helper on either target. The only input stream to
//! the helper carries an optional password line, then a receipt on Stop or EOF
//! on loss of the gateway. The approved command inherits neither.

use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use swage_core::ToolError;
use tokio::process::Command;

use super::{Purpose, Request, failed, invalid};

pub(super) fn valid_destination(machine: &str) -> bool {
    !machine.is_empty()
        && !machine.starts_with('-')
        && machine
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:@[]%".contains(&byte))
}

fn helper(destination: Option<&str>, arguments: &[&str]) -> Result<Command, ToolError> {
    let script = include_str!("run.sh");
    let mut process = match destination {
        None => {
            let mut sh = Command::new("/bin/sh");
            sh.args(["-c", script, "sh"]).args(arguments);
            sh
        }
        Some(host) => {
            // SSH passes one string to the login shell. Quote even the
            // helper itself, keeping every argument a separate literal.
            let line = shlex::try_join(
                ["/bin/sh", "-c", script, "sh"]
                    .into_iter()
                    .chain(arguments.iter().copied()),
            )
            .map_err(|_| invalid("Invalid SSH command."))?;
            let mut ssh = Command::new("/usr/bin/ssh");
            ssh.args([
                "-T",
                "-oBatchMode=yes",
                "-oConnectTimeout=15",
                "-oServerAliveInterval=15",
                "-oStrictHostKeyChecking=yes",
                "-oClearAllForwardings=yes",
                "-oForwardAgent=no",
                "-oForwardX11=no",
                "-oPermitLocalCommand=no",
                "--",
                host,
                &line,
            ]);
            ssh
        }
    };
    swage_sandbox::construct_environment(
        &mut process,
        swage_sandbox::CommandPlacement::OperatorAccount,
    );
    process
        .current_dir("/")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    Ok(process)
}

/// A shell can read its program from a file instead of the executable
/// itself. Leave inline commands and stdin alone. The helper runs from /.
fn shell_operand(command: &[String]) -> Result<&str, ToolError> {
    let name = command[0].rsplit('/').next().unwrap_or_default();
    if !matches!(name, "sh" | "bash" | "dash" | "ksh" | "zsh") {
        return Ok("");
    }
    let mut args = command[1..].iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" | "-" => return Ok(args.next().map_or("", String::as_str)),
            "--rcfile" | "--init-file" => {
                args.next();
            }
            "--debug" | "--debugger" | "--dump-po-strings" | "--dump-strings" | "--help"
            | "--login" | "--noediting" | "--noprofile" | "--norc" | "--posix"
            | "--pretty-print" | "--restricted" | "--verbose" | "--version" => {}
            option if option.starts_with("--") => {
                return Err(invalid(
                    "Cannot identify the script after this shell option.",
                ));
            }
            option if option.starts_with(['-', '+']) => {
                if option.starts_with('-') && option.contains(['c', 's']) {
                    break;
                }
                if option.ends_with(['o', 'O']) {
                    args.next();
                }
            }
            path => return Ok(path),
        }
    }
    Ok("")
}

/// A script stays on its machine. A command's exact permission includes
/// the script version as well as the original executable and arguments.
pub(super) async fn script_digest(
    request: &Request,
    purpose: Purpose,
) -> Result<Option<String>, ToolError> {
    let arguments = match (&request.command, &request.script) {
        (Some(command), None) => vec!["inspect", &command[0], shell_operand(command)?],
        (None, Some(path)) => vec!["digest", path.as_str()],
        _ => return Err(invalid("Expected one command or script.")),
    };
    let mut probe = helper(request.machine.as_deref(), &arguments)?;
    // A schedule may name an offline computer. An unversioned command
    // can only run a binary: the target checks that again before sudo.
    // A live call must not wait indefinitely on a second connection.
    let remote_command = request.machine.is_some() && request.command.is_some();
    let output = match tokio::time::timeout(Duration::from_secs(15), probe.output()).await {
        Err(_) if remote_command && matches!(purpose, Purpose::Schedule) => return Ok(None),
        Err(_) => return Err(failed("The script check timed out.")),
        Ok(Err(e)) => return Err(failed(format!("Could not check the script: {e}"))),
        Ok(Ok(output)) if remote_command && output.status.code() == Some(255) => return Ok(None),
        Ok(Ok(output)) => output,
    };
    let hash = String::from_utf8_lossy(&output.stdout);
    let hash = hash.split_ascii_whitespace().next().unwrap_or_default();
    if output.status.success() && request.command.is_some() && hash == "binary" {
        return Ok(None);
    }
    if !output.status.success() || hash.len() != 96 || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(failed(
            "Could not confirm the script version on the target computer.",
        ));
    }
    Ok(Some(hash.to_owned()))
}

pub(super) const INCOMPLETE: &str =
    "Swage stopped collecting output because a separate process kept the stream open.\n";

pub(super) fn command(request: &Request, digest: Option<&str>) -> Result<Command, ToolError> {
    let mode = if request.login.is_some() {
        "password"
    } else {
        "noninteractive"
    };
    let mut args = vec![mode, INCOMPLETE];
    match (&request.command, &request.script, digest) {
        (Some(command), None, version) => {
            args.extend([
                "command",
                version.unwrap_or("binary"),
                shell_operand(command)?,
            ]);
            args.extend(command.iter().map(String::as_str));
        }
        (None, Some(path), Some(hash)) => args.extend(["script", path, hash]),
        _ => return Err(invalid("Missing command or script version.")),
    }
    let mut process = helper(request.machine.as_deref(), &args)?;
    // On a dropped execution, EOF starts cleanup. The local shell must
    // survive to remove the private directory after sudo returns.
    process.kill_on_drop(request.machine.is_some());
    Ok(process)
}

/// One line in a fresh pipe before spawning. Keep below the POSIX minimum
/// pipe capacity so this write never needs the reader to have started.
pub(super) fn private_input(
    process: &mut Command,
    password: Option<&str>,
) -> Result<std::io::PipeWriter, ToolError> {
    let pipe_failed = |_| failed("Could not prepare the private password pipe.");
    let (reader, mut writer) = std::io::pipe().map_err(pipe_failed)?;
    if let Some(password) = password {
        if password.is_empty() || password.len() >= 512 || password.contains(['\r', '\n', '\0']) {
            return Err(failed(
                "The stored password is empty, too long or contains a line break.",
            ));
        }
        writeln!(writer, "{password}").map_err(pipe_failed)?;
    }
    process.stdin(reader);
    Ok(writer)
}
