//! Run the same fixed helper on either target. The only input stream to
//! the helper is the password pipe. Neither sudo nor its child inherits it.

use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use swage_core::ToolError;
use tokio::process::Command;

use super::{Request, failed, invalid};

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

/// The script stays on its machine. Only the digest comes back, and the
/// helper checks a private snapshot against it before running that copy.
pub(super) async fn script_digest(
    destination: Option<&str>,
    path: &str,
) -> Result<String, ToolError> {
    let mut probe = helper(destination, &["digest", path])?;
    let output = tokio::time::timeout(Duration::from_secs(15), probe.output())
        .await
        .map_err(|_| failed("The script check timed out."))?
        .map_err(|e| failed(format!("Could not check the script: {e}")))?;
    let hash = String::from_utf8_lossy(&output.stdout);
    let hash = hash.split_ascii_whitespace().next().unwrap_or_default();
    if !output.status.success() || hash.len() != 96 || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(failed(
            "Could not confirm the script version on the target computer.",
        ));
    }
    Ok(hash.to_owned())
}

pub(super) fn command(request: &Request, digest: Option<&str>) -> Result<Command, ToolError> {
    let mode = if request.login.is_some() {
        "password"
    } else {
        "noninteractive"
    };
    let mut args = vec![mode];
    match (&request.command, &request.script, digest) {
        (Some(command), None, None) => {
            args.push("command");
            args.extend(command.iter().map(String::as_str));
        }
        (None, Some(path), Some(hash)) => args.extend(["script", path, hash]),
        _ => return Err(invalid("Missing command or script version.")),
    }
    helper(request.machine.as_deref(), &args)
}

/// One line in a fresh pipe before spawning. Keep below the POSIX minimum
/// pipe capacity so this write never needs the reader to have started.
pub(super) fn private_input(password: &str) -> Result<Stdio, ToolError> {
    if password.is_empty() || password.len() >= 512 || password.contains(['\r', '\n', '\0']) {
        return Err(failed(
            "The stored password is empty, too long or contains a line break.",
        ));
    }
    let pipe_failed = |_| failed("Could not prepare the private password pipe.");
    let (reader, mut writer) = std::io::pipe().map_err(pipe_failed)?;
    writeln!(writer, "{password}").map_err(pipe_failed)?;
    Ok(reader.into())
}
