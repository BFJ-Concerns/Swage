//! Run the same fixed helper on either target. The only input stream to
//! the helper carries an optional password line, then a launch byte and EOF
//! on Stop or loss of the gateway. The approved command inherits neither.

use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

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
    let script = include_str!("prepare.py");
    let launcher = ["/usr/bin/python3", "-I", "-S", "-c", script];
    let mut process = match destination {
        None => {
            let mut python = Command::new(launcher[0]);
            python.args(&launcher[1..]).args(arguments);
            python
        }
        Some(host) => {
            // SSH passes one string to the login shell. Quote even the
            // helper itself, keeping every argument a separate literal.
            let line = shlex::try_join(launcher.into_iter().chain(arguments.iter().copied()))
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

/// A dropped SSH client can leave a ProxyCommand waiting on a connection.
/// Kill its group only while the client is still ours. The local launch
/// helper instead needs EOF and time to clean up after sudo.
pub(super) struct Helper {
    pub(super) child: tokio::process::Child,
    kill_group: bool,
}

impl Helper {
    pub(super) fn spawn(process: &mut Command) -> io::Result<Self> {
        let kill_group = process.get_kill_on_drop();
        let child = process
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        Ok(Self { child, kill_group })
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if self.kill_group
            && let Some(pid) = self.child.id()
        {
            // SAFETY: no pointers. The child leads this group and id()
            // is None once wait has released the process identity.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

async fn inspect(process: &mut Command) -> io::Result<std::process::Output> {
    let mut helper = Helper::spawn(process)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let child = &mut helper.child;
    tokio::try_join!(
        child
            .stdout
            .as_mut()
            .expect("piped stdout")
            .read_to_end(&mut stdout),
        child
            .stderr
            .as_mut()
            .expect("piped stderr")
            .read_to_end(&mut stderr)
    )?;
    Ok(std::process::Output {
        stdout,
        stderr,
        status: child.wait().await?,
    })
}

/// A shell can read its program from a file instead of the executable
/// itself. Leave inline commands and stdin alone. The helper runs from /.
fn shell_operand(command: &[String]) -> Result<Option<usize>, ToolError> {
    let name = command[0].rsplit('/').next().unwrap_or_default();
    if !matches!(name, "sh" | "bash" | "dash" | "ksh" | "zsh") {
        return Ok(None);
    }
    let mut args = command.iter().enumerate().skip(1);
    while let Some((index, arg)) = args.next() {
        match arg.as_str() {
            "--" | "-" => return Ok(args.next().map(|(i, _)| i)),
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
            _ => return Ok(Some(index)),
        }
    }
    Ok(None)
}

/// A script stays on its machine. A command's exact permission includes
/// the script version as well as the original executable and arguments.
pub(super) async fn script_digest(
    request: &Request,
    purpose: Purpose,
) -> Result<Option<String>, ToolError> {
    let arguments = match (&request.command, &request.script) {
        (Some(command), None) => vec![
            "inspect",
            &command[0],
            shell_operand(command)?.map_or("", |i| &command[i]),
        ],
        (None, Some(path)) => vec!["digest", path.as_str()],
        _ => return Err(invalid("Expected one command or script.")),
    };
    let mut probe = helper(request.machine.as_deref(), &arguments)?;
    // EOF also reaches an SSH target. A local check runs in one process,
    // with no shell pipeline left behind when the future is dropped.
    let _control = private_input(&mut probe, None)?;
    // A schedule may name an offline computer. An unversioned command
    // can only run a binary: the target checks that again before sudo.
    // A live call must not wait indefinitely on a second connection.
    let remote_command = request.machine.is_some() && request.command.is_some();
    let output = match tokio::time::timeout(Duration::from_secs(15), inspect(&mut probe)).await {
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

pub(super) fn command(
    request: &Request,
    digest: Option<&str>,
    tag: &str,
) -> Result<Command, ToolError> {
    let mode = if request.login.is_some() {
        "password"
    } else {
        "noninteractive"
    };
    let supervisor = concat!(
        include_str!("supervision.py"),
        "\n",
        include_str!("runner.py")
    );
    let mut args = vec![mode, supervisor, tag];
    let index;
    match (&request.command, &request.script, digest) {
        (Some(command), None, version) => {
            index = shell_operand(command)?.unwrap_or_default().to_string();
            args.extend(["command", version.unwrap_or("binary"), &index]);
            args.extend(command.iter().map(String::as_str));
        }
        (None, Some(path), Some(hash)) => args.extend(["script", hash, "0", path]),
        _ => return Err(invalid("Missing command or script version.")),
    }
    let mut process = helper(request.machine.as_deref(), &args)?;
    // On a dropped execution, EOF starts cleanup. The local helper must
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
