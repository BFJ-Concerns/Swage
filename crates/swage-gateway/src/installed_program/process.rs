//! Starting a maker's program and speaking with it in lines of JSON.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use swage_core::{HeldSecretValue, RegisteredSecretValues};
use swage_sandbox::{ChildProcessManager, CommandPlacement, construct_environment};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines,
};
use tokio::task::JoinHandle;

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

    /// What the person has `name` set to in the environment the programs'
    /// folders are found by.
    fn variable(&self, name: &str) -> Option<OsString>;

    /// An empty folder for the files of one run, which nobody else on the
    /// machine may read. It goes as it is dropped, or where that never
    /// happens, as the gateway next starts.
    fn folder(&self) -> std::io::Result<TempDir>;

    /// Keep `value`, which a program is handed, out of all that is shown and
    /// recorded from now on.
    fn conceal(&self, value: &str);
}

/// Where the files of a run are kept, beneath the data root.
const RUN_FILES: &str = "program-runs";

/// Remove the files of runs that a gateway on `data_root` was cut off in. No
/// run may have started yet.
pub(crate) fn clear_run_files(data_root: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(data_root.join(RUN_FILES)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Starts the programs installed on this machine.
pub(crate) struct Installed {
    data_root: PathBuf,
    secrets: RegisteredSecretValues,
    /// The values programs have been handed. Each is kept out of what is
    /// shown and recorded for as long as the gateway runs, since whoever a
    /// program hands one to can repeat it after the run.
    concealed: Mutex<Vec<HeldSecretValue>>,
}

impl Installed {
    pub(crate) fn new(data_root: PathBuf, secrets: RegisteredSecretValues) -> Self {
        Self {
            data_root,
            secrets,
            concealed: Mutex::default(),
        }
    }
}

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

    fn variable(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name).filter(|value| !value.is_empty())
    }

    fn folder(&self) -> std::io::Result<TempDir> {
        let runs = self.data_root.join(RUN_FILES);
        std::fs::create_dir_all(&runs)?;
        TempDir::with_prefix_in("run-", runs)
    }

    fn conceal(&self, value: &str) {
        let mut concealed = self
            .concealed
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if concealed.iter().all(|known| known.value() != value) {
            concealed.push(self.secrets.hold(value));
        }
    }
}

/// A program at work.
pub(crate) struct Running {
    input: Option<Box<dyn AsyncWrite + Send + Unpin>>,
    output: Lines<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
    errors: Arc<Mutex<Vec<u8>>>,
    /// What reads the error output, until it has read all of it.
    reading_errors: Option<JoinHandle<()>>,
    process: Option<ChildProcessManager>,
}

/// What a program that was asked nothing had to say.
pub(crate) struct Output {
    pub(crate) text: String,
    /// The end of its error output.
    pub(crate) errors: String,
    /// Whether it ended by itself and called that a success.
    pub(crate) succeeded: bool,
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
            reading_errors: None,
            process: None,
        }
    }

    /// Read the program's error output to its end, keeping the last of it: a
    /// pipe nobody reads would stall the program once full.
    fn keep_errors(&mut self, mut from: impl AsyncRead + Send + Unpin + 'static) {
        let kept = Arc::clone(&self.errors);
        self.reading_errors = Some(tokio::spawn(async move {
            // A cut key's suffix is no longer recognisable to the masker.
            // Discard it through the next separator, even across reads. Keep
            // bytes until display so a split UTF-8 character stays intact.
            let mut skipping_word = false;
            let mut piece = [0; 1024];
            while let Ok(read @ 1..) = from.read(&mut piece).await {
                let mut kept = kept.lock().unwrap_or_else(|error| error.into_inner());
                kept.extend_from_slice(&piece[..read]);
                let excess = kept.len().saturating_sub(ERROR_OUTPUT_KEPT);
                if excess > 0 {
                    skipping_word = !kept[excess - 1].is_ascii_whitespace();
                    kept.drain(..excess);
                }
                if skipping_word {
                    if let Some(end) = kept.iter().position(u8::is_ascii_whitespace) {
                        kept.drain(..=end);
                        skipping_word = false;
                    } else {
                        kept.clear();
                    }
                }
            }
        }));
    }

    /// The end of what the program wrote to its error output.
    pub(crate) fn errors(&self) -> String {
        let kept = self
            .errors
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        String::from_utf8_lossy(&kept).trim().to_owned()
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
                // It may hold a key: nothing says what the program printed.
                Err(_) => tracing::debug!(
                    length = line.len(),
                    "a program wrote a line that is no message"
                ),
            }
        }
        Ok(None)
    }

    /// Everything a program that is asked nothing writes until it ends.
    pub(crate) async fn output(mut self) -> std::io::Result<Output> {
        self.close_input();
        let mut text = String::new();
        while let Some(line) = self.output.next_line().await? {
            text.push_str(&line);
            text.push('\n');
        }
        // The program may have closed its output with more to say on the
        // other stream, which something it left running may hold open.
        if let Some(reading) = self.reading_errors.take() {
            let _ = tokio::time::timeout(STOP_GRACE, reading).await;
        }
        let succeeded = match &mut self.process {
            Some(process) => matches!(
                tokio::time::timeout(STOP_GRACE, process.wait_for_exit()).await,
                Ok(Ok(status)) if status.success()
            ),
            None => true,
        };
        let errors = self.errors();
        self.stop().await;
        Ok(Output {
            text,
            errors,
            succeeded,
        })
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
        // Dropped before the process, and where nothing waits for this to
        // finish as well.
        let _group = Group(process.pid().cast_signed());
        if let Err(error) = process.graceful_shutdown(STOP_GRACE).await {
            tracing::warn!(%error, "a maker's program did not stop");
        }
    }
}

impl Drop for Running {
    /// The program itself is killed as its handle goes; what it started goes
    /// here, where nothing waited for it to stop.
    fn drop(&mut self) {
        if let Some(process) = &self.process {
            drop(Group(process.pid().cast_signed()));
        }
    }
}

/// Everything a program started, stopped as this goes.
struct Group(libc::pid_t);

impl Drop for Group {
    fn drop(&mut self) {
        // Safety: signals a process group this gateway made for the program.
        // An empty group is an error the call reports and nothing else.
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn installed() -> Installed {
        Installed::new(PathBuf::new(), RegisteredSecretValues::default())
    }

    /// A run's files may hold the person's key, so those of a run that the
    /// gateway was cut off in go as it next starts.
    #[test]
    fn the_files_of_a_run_cut_off_go_as_the_gateway_next_starts() {
        let root = tempfile::tempdir().unwrap();
        let installed = Installed::new(root.path().to_owned(), RegisteredSecretValues::default());
        let kept = root.path().join("config.toml");
        std::fs::write(&kept, "").unwrap();
        // A run cut off drops nothing.
        let folder = installed.folder().unwrap().keep();
        std::fs::write(folder.join("setup.json"), "a key").unwrap();
        clear_run_files(root.path()).unwrap();
        assert!(!folder.exists());
        assert!(kept.exists());
        clear_run_files(root.path()).unwrap();
        installed.folder().unwrap();
    }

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
        let mut running = installed()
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
    async fn a_key_cut_from_error_output_stays_out_until_the_next_word() {
        // The cut falls inside the key, with several more reads of it to
        // come. The program can stop there or go on to give a useful error.
        let key = "x".repeat(2 * ERROR_OUTPUT_KEPT + 1);
        for (after, expected) in [("", ""), ("\npermission denied", "permission denied")] {
            let mut running = Running::over(tokio::io::sink(), tokio::io::empty());
            let errors = format!("refused {key}tail{after}");
            running.keep_errors(std::io::Cursor::new(errors));
            assert_eq!(running.output().await.unwrap().errors, expected);
        }
    }

    #[tokio::test]
    async fn a_program_s_output_is_all_of_both_streams_and_how_it_ended() {
        let output = installed()
            .launch(shell(
                "echo listed; exec >&-; sleep 0.2; echo signed in >&2; exit 3",
            ))
            .unwrap()
            .output()
            .await
            .unwrap();
        assert_eq!(output.text, "listed\n");
        assert_eq!(output.errors, "signed in");
        assert!(!output.succeeded);
    }

    /// Start a program that runs `first` and then a child, and give the
    /// child's id.
    async fn with_a_child(first: &str) -> (Running, i64) {
        let mut running = installed()
            .launch(shell(&format!(
                r#"{first} sleep 300 >/dev/null 2>&1 & echo "{{\"child\":$!}}"; wait"#
            )))
            .unwrap();
        let child = running.next().await.unwrap().unwrap()["child"]
            .as_i64()
            .unwrap();
        (running, child)
    }

    #[tokio::test]
    async fn stopping_a_program_stops_what_it_started() {
        let (running, child) = with_a_child("").await;
        running.stop().await;
        ends(child).await;
    }

    #[tokio::test]
    async fn a_stop_nobody_waits_out_stops_what_the_program_started() {
        let (running, child) = with_a_child("trap '' TERM;").await;
        let waited = tokio::time::timeout(Duration::from_millis(50), running.stop()).await;
        assert!(waited.is_err(), "the program is still stopping");
        ends(child).await;
    }

    async fn ends(child: i64) {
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
