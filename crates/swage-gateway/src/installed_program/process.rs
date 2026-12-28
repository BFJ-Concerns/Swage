//! Starting a maker's program and speaking with it in lines of JSON.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use swage_core::secret_masking::{mask_passage, value_across, whole_characters};
use swage_core::{HeldSecretValue, RegisteredSecretValues};
use swage_sandbox::{ChildProcessManager, CommandPlacement, construct_environment};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines,
};
use tokio::task::JoinHandle;

/// How long a program has to stop once told to.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// How much of the end of a program's error output is shown.
const ERROR_OUTPUT_KEPT: usize = 4 * 1024;

/// How much before that is held, to find a stored value that the cut falls
/// inside.
const ERROR_OUTPUT_AROUND: usize = 64 * 1024;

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
        running.secrets = self.secrets.clone();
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
    errors: Arc<Mutex<ErrorOutput>>,
    /// The stored values, which its error output may repeat.
    secrets: RegisteredSecretValues,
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

/// What a program has written to its error output, or the end of it.
#[derive(Default)]
struct ErrorOutput {
    bytes: Vec<u8>,
    /// Whether that was all.
    ended: bool,
}

impl ErrorOutput {
    fn shown(&self, values: &[String]) -> String {
        let text = String::from_utf8_lossy(match self.ended {
            true => &self.bytes,
            false => whole_characters(&self.bytes),
        });
        let mut from = text.ceil_char_boundary(text.len().saturating_sub(ERROR_OUTPUT_KEPT));
        // Begin behind a stored value and behind a word: a key that Swage
        // does not know can be cut as well.
        while from > 0 && from < text.len() {
            if let Some(value) = value_across(&text, from, false, values) {
                from = value.end;
            } else if text[..from].ends_with(|last: char| last.is_ascii_whitespace()) {
                break;
            } else {
                from = text[from..]
                    .find(|next: char| next.is_ascii_whitespace())
                    .map_or(text.len(), |space| from + space + 1);
            }
        }
        let to = match self.ended {
            true => None,
            false => value_across(&text, text.len(), true, values),
        }
        .map_or(text.len(), |value| value.start);
        let mut shown = text[from.min(to)..to].to_owned();
        mask_passage(&mut shown, values);
        shown.trim().to_owned()
    }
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
            secrets: RegisteredSecretValues::default(),
            reading_errors: None,
            process: None,
        }
    }

    /// Read the program's error output to its end, keeping the last of it: a
    /// pipe nobody reads would stall the program once full.
    fn keep_errors(&mut self, mut from: impl AsyncRead + Send + Unpin + 'static) {
        let kept = Arc::clone(&self.errors);
        self.reading_errors = Some(tokio::spawn(async move {
            const HELD: usize = ERROR_OUTPUT_AROUND + ERROR_OUTPUT_KEPT;
            let lock = || kept.lock().unwrap_or_else(|error| error.into_inner());
            let mut piece = [0; 1024];
            while let Ok(read @ 1..) = from.read(&mut piece).await {
                let bytes = &mut lock().bytes;
                bytes.extend_from_slice(&piece[..read]);
                // Seldom, since it moves all that stays.
                if bytes.len() > 2 * HELD {
                    bytes.drain(..bytes.len() - HELD);
                }
            }
            lock().ended = true;
        }));
    }

    /// The end of what the program has written to its error output, with
    /// stored values masked and none begun or ended by where it stops.
    pub(crate) fn errors(&self) -> String {
        let kept = self
            .errors
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.secrets.with_current(|values| kept.shown(values))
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

    /// The program's error output once `script` has written it, with `values`
    /// stored.
    async fn errors_of(script: &str, values: &[&str]) -> String {
        let secrets = RegisteredSecretValues::default();
        secrets.replace(values.iter().map(|value| (*value).to_owned()).collect());
        let mut errors = Installed::new(PathBuf::new(), secrets.clone())
            .launch(shell(script))
            .unwrap()
            .output()
            .await
            .unwrap()
            .errors;
        secrets.mask(&mut errors);
        errors
    }

    #[tokio::test]
    async fn none_of_a_key_of_several_lines_is_kept_where_the_cut_falls_in_it() {
        let key = "QZJKVWXY\nJQKZWVYX\nXYWVKJZQ";
        for of_key in 1..key.len() {
            // The last 4 KiB begin `of_key` bytes before the key's end.
            let after = " denied".repeat(1000)[..ERROR_OUTPUT_KEPT - of_key].to_owned();
            let errors =
                errors_of(&format!("printf '%s' 'refused {key}{after}' >&2"), &[key]).await;
            assert!(!errors.contains(['Q', 'J', 'X', 'K']), "{of_key}: {errors}");
            assert!(errors.starts_with("denied"), "{of_key}: {errors}");
        }
    }

    /// What is written is read as it comes, so a message can be asked for
    /// while a key in it is still on its way.
    #[tokio::test]
    async fn a_key_still_being_written_is_not_in_the_errors_so_far() {
        let secrets = RegisteredSecretValues::default();
        secrets.replace(vec!["QZJKVWXY".into()]);
        let mut running = Installed::new(PathBuf::new(), secrets)
            .launch(shell(
                "printf 'refused QZJK' >&2; echo '{}'; read line; printf 'VWXY' >&2; exec 2>&-; echo '{}'; read line",
            ))
            .unwrap();
        running.next().await.unwrap().unwrap();
        for _ in 0..50 {
            if !running.errors().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(running.errors(), "refused");
        running.send(&json!({})).await.unwrap();
        running.next().await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(running.errors(), "refused [REDACTED_SECRET]");
        running.stop().await;
    }

    #[test]
    fn errors_that_end_in_a_split_character_show_none_of_the_key() {
        let key = "QZJKéVWXY";
        for written in 1..key.len() {
            let errors = ErrorOutput {
                bytes: [b"refused ", &key.as_bytes()[..written]].concat(),
                ended: false,
            };
            assert_eq!(errors.shown(&[key.into()]), "refused", "{written}");
        }
    }

    /// Text encoded too deeply to be searched is withheld from any cut on.
    #[test]
    fn long_errors_encoded_too_deeply_to_search_are_withheld() {
        let errors = ErrorOutput {
            bytes: format!("{}%{}20", "word ".repeat(1_000), "25".repeat(12)).into_bytes(),
            ended: true,
        };
        assert_eq!(errors.shown(&["fixture-secret".into()]), "");
    }

    /// A program that has said all it will may end on a letter that a key
    /// happens to begin with.
    #[tokio::test]
    async fn a_finished_message_is_kept_to_its_last_letter() {
        assert_eq!(
            errors_of("printf 'no plan Q' >&2", &["QZJKVWXY"]).await,
            "no plan Q"
        );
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
