//! Starting a maker's program and speaking with it in lines of JSON.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use swage_sandbox::{ChildProcessManager, CommandPlacement, construct_environment};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines,
};

/// How long a program has to stop once told to.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// How much of the end of a program's error output is kept.
const ERROR_OUTPUT_KEPT: usize = 4 * 1024;

/// How a program is started. It is found on the gateway's own path and runs
/// as installed.
#[derive(Debug, Clone)]
pub(crate) struct Launch {
    pub(crate) command: String,
    pub(crate) args: Vec<OsString>,
    /// What the program is given beyond the environment of a program that
    /// works on the person's own account, which holds no key.
    pub(crate) environment: Vec<(&'static str, OsString)>,
    pub(crate) directory: Option<PathBuf>,
}

/// What starts programs: the machine, or a test's stand-in for one.
pub(crate) trait Launcher: Send + Sync {
    fn launch(&self, launch: Launch) -> std::io::Result<Running>;

    /// The home folder the programs it starts keep what is theirs in.
    fn home(&self) -> Option<PathBuf>;
}

/// Starts the program installed on this machine.
pub(crate) struct Installed;

impl Launcher for Installed {
    fn launch(&self, launch: Launch) -> std::io::Result<Running> {
        let mut command = tokio::process::Command::new(&launch.command);
        construct_environment(&mut command, CommandPlacement::OperatorAccount);
        command
            .args(launch.args)
            .envs(launch.environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own group, so that what it started stops with it.
            .process_group(0);
        if let Some(directory) = launch.directory {
            command.current_dir(directory);
        }
        let mut process = ChildProcessManager::spawn(command).map_err(std::io::Error::other)?;
        let (Some(input), Some(output), Some(errors)) = (
            process.take_stdin(),
            process.take_stdout(),
            process.take_stderr(),
        ) else {
            return Err(std::io::Error::other("the program has no pipes"));
        };
        let mut running = Running::over(input, output);
        running.process = Some(process);
        running.keep_errors(errors);
        Ok(running)
    }

    fn home(&self) -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

/// A program at work.
pub(crate) struct Running {
    input: Option<Box<dyn AsyncWrite + Send + Unpin>>,
    output: Lines<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
    errors: Arc<Mutex<String>>,
    process: Option<ChildProcessManager>,
}

impl Running {
    /// A program reached over the given streams.
    pub(crate) fn over(
        input: impl AsyncWrite + Send + Unpin + 'static,
        output: impl AsyncRead + Send + Unpin + 'static,
    ) -> Self {
        let output: Box<dyn AsyncRead + Send + Unpin> = Box::new(output);
        Self {
            input: Some(Box::new(input)),
            output: BufReader::new(output).lines(),
            errors: Arc::default(),
            process: None,
        }
    }

    /// Read the program's error output to its end, keeping the last of it: a
    /// pipe nobody reads would stall the program once full.
    fn keep_errors(&self, mut from: impl AsyncRead + Send + Unpin + 'static) {
        let kept = Arc::clone(&self.errors);
        tokio::spawn(async move {
            let mut piece = [0; 1024];
            while let Ok(read @ 1..) = from.read(&mut piece).await {
                let mut kept = kept.lock().unwrap_or_else(|error| error.into_inner());
                kept.push_str(&String::from_utf8_lossy(&piece[..read]));
                let excess = kept.len().saturating_sub(ERROR_OUTPUT_KEPT);
                let excess = kept.ceil_char_boundary(excess);
                kept.drain(..excess);
            }
        });
    }

    /// The end of what the program wrote to its error output.
    pub(crate) fn errors(&self) -> String {
        let kept = self
            .errors
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        kept.trim().to_owned()
    }

    pub(crate) async fn send(&mut self, message: &Value) -> std::io::Result<()> {
        self.write(&format!("{message}\n")).await
    }

    pub(crate) async fn write(&mut self, text: &str) -> std::io::Result<()> {
        let Some(input) = &mut self.input else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        input.write_all(text.as_bytes()).await?;
        input.flush().await
    }

    /// Tell the program there is nothing more to read.
    pub(crate) fn close_input(&mut self) {
        self.input = None;
    }

    /// The program's next message, passing over lines that are none; `None`
    /// once it has closed its output. Loses nothing where it is dropped
    /// before it is done.
    pub(crate) async fn next(&mut self) -> std::io::Result<Option<Value>> {
        while let Some(line) = self.output.next_line().await? {
            match serde_json::from_str(&line) {
                Ok(message) => return Ok(Some(message)),
                Err(_) if line.trim().is_empty() => {}
                Err(_) => tracing::debug!(%line, "a program wrote a line that is no message"),
            }
        }
        Ok(None)
    }

    /// Everything a program that is asked nothing writes until it ends, and
    /// the end of its error output.
    pub(crate) async fn output(mut self) -> std::io::Result<(String, String)> {
        self.close_input();
        let mut output = String::new();
        while let Some(line) = self.output.next_line().await? {
            output.push_str(&line);
            output.push('\n');
        }
        let errors = self.errors();
        self.stop().await;
        Ok((output, errors))
    }

    /// Let the program close down by itself now that its work is done, which
    /// is when it may still be keeping its conversation, then stop whatever
    /// is left.
    pub(crate) async fn finish(mut self) {
        self.close_input();
        if let Some(process) = &mut self.process {
            let _ = tokio::time::timeout(STOP_GRACE, process.wait_for_exit()).await;
        }
        self.stop().await;
    }

    /// Stop the program and everything it started.
    pub(crate) async fn stop(mut self) {
        self.close_input();
        let Some(mut process) = self.process.take() else {
            return;
        };
        let group = process.pid().cast_signed();
        if let Err(error) = process.graceful_shutdown(STOP_GRACE).await {
            tracing::warn!(%error, "a maker's program did not stop");
        }
        stop_group(group);
    }
}

impl Drop for Running {
    /// The program itself is killed as its handle goes; what it started goes
    /// here, where nothing waited for it to stop.
    fn drop(&mut self) {
        if let Some(process) = &self.process {
            stop_group(process.pid().cast_signed());
        }
    }
}

fn stop_group(group: libc::pid_t) {
    // Safety: signals a process group this gateway made for the program. An
    // empty group is an error the call reports and nothing else.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shell(script: &str) -> Launch {
        Launch {
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            environment: vec![("GIVEN", "yes".into())],
            directory: None,
        }
    }

    #[tokio::test]
    async fn messages_pass_both_ways_and_other_lines_are_passed_over() {
        let mut running = Installed
            .launch(shell(
                r#"echo starting; read line; echo "$line"; echo "{\"given\":\"$GIVEN\"}"; echo oh no >&2"#,
            ))
            .unwrap();
        running.send(&json!({"asked": 1})).await.unwrap();
        assert_eq!(running.next().await.unwrap(), Some(json!({"asked": 1})));
        assert_eq!(running.next().await.unwrap(), Some(json!({"given": "yes"})));
        assert_eq!(running.next().await.unwrap(), None);
        for _ in 0..50 {
            if !running.errors().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(running.errors(), "oh no");
        running.stop().await;
    }

    #[tokio::test]
    async fn stopping_a_program_stops_what_it_started() {
        let mut running = Installed
            .launch(shell(
                r#"sleep 300 >/dev/null 2>&1 & echo "{\"child\":$!}"; wait"#,
            ))
            .unwrap();
        let child = running.next().await.unwrap().unwrap()["child"]
            .as_i64()
            .unwrap();
        running.stop().await;
        let alive = || {
            std::fs::read_to_string(format!("/proc/{child}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z "))
        };
        for _ in 0..50 {
            if !alive() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the program's own child outlived it");
    }
}
