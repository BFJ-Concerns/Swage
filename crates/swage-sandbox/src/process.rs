//! Child process lifecycle management.
//!
//! Spawns, monitors, and terminates sandboxed agent child processes.
//! Handles graceful shutdown with configurable grace period, forceful
//! termination, and die-with-parent on Linux.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::process::ExitStatus;
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Duration;

use swage_core::SandboxError;

/// Manages the lifecycle of a sandboxed child process.
///
/// Created by calling [`ChildProcessManager::spawn`]. The manager owns the
/// child handle and exposes lifecycle controls: PID queries, running checks,
/// graceful shutdown with a configurable grace period, and force kill.
///
/// On Linux, the child is spawned with `PR_SET_PDEATHSIG` so it receives
/// SIGTERM if the host process terminates unexpectedly — credentials and state
/// cannot leak through an orphaned child. It is started from a thread that
/// lasts as long as the host process ([`on_the_starting_thread`]), so nothing
/// else about the host's threads ends it.
pub struct ChildProcessManager {
    child: tokio::process::Child,
    pid: u32,
}

impl ChildProcessManager {
    /// Spawns a child process from the given command. Called within a Tokio
    /// runtime, which is the one that waits on the child.
    ///
    /// On Linux, sets `PR_SET_PDEATHSIG` via `prctl` in a `pre_exec` closure
    /// so the child receives `SIGTERM` when the host process dies.
    pub fn spawn(mut command: tokio::process::Command) -> Result<Self, SandboxError> {
        #[cfg(target_os = "linux")]
        {
            let host = std::process::id();
            // Safety: prctl and getppid are async-signal-safe; this runs
            // between fork and exec in the child process. No allocations, no
            // Rust runtime.
            unsafe {
                command.pre_exec(move || {
                    let ret = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
                    if ret != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // A host that died before the call above sends nothing.
                    if libc::getppid().cast_unsigned() != host {
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
        }

        // A cancelled startup or a dropped sandbox can release the final
        // handle before graceful shutdown is possible.
        command.kill_on_drop(true);
        let runtime = tokio::runtime::Handle::current();
        let child = on_the_starting_thread(move || {
            let _entered = runtime.enter();
            command.spawn()
        })
        .and_then(|spawned| spawned)
        .map_err(|e| SandboxError::SpawnFailed {
            message: format!("failed to spawn child process: {e}"),
        })?;

        let pid = child.id().ok_or_else(|| SandboxError::SpawnFailed {
            message: "child process exited immediately after spawn".into(),
        })?;

        Ok(Self { child, pid })
    }

    /// Returns the child process PID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Take ownership of the child's stdin pipe, if one was configured.
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin.take()
    }

    /// Take ownership of the child's stdout pipe, if one was configured.
    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    /// Take ownership of the child's stderr pipe, if one was configured.
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// Returns true if the child process is still running.
    ///
    /// Uses a non-blocking `try_wait` — does not block the caller.
    pub fn is_running(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,     // No exit status yet — still running.
            Ok(Some(_)) => false, // Exited.
            Err(_) => false,      // Error querying state — treat as exited.
        }
    }

    /// Waits asynchronously for the child process to exit.
    pub async fn wait_for_exit(&mut self) -> Result<ExitStatus, SandboxError> {
        self.child
            .wait()
            .await
            .map_err(|e| SandboxError::SpawnFailed {
                message: format!("error waiting for child process: {e}"),
            })
    }

    /// Sends SIGTERM and waits for the child to exit within `grace_period`.
    ///
    /// If the child does not exit in time, falls back to SIGKILL and waits
    /// for the reap. Succeeds silently if the child has already exited.
    ///
    /// The timed future only waits on a child handle. On timeout this method
    /// immediately sends SIGKILL and reaps the same child synchronously below.
    pub async fn graceful_shutdown(&mut self, grace_period: Duration) -> Result<(), SandboxError> {
        // Nothing to do if already exited — idempotent.
        if !self.is_running() {
            return Ok(());
        }

        // Send SIGTERM and give the child time to shut down cleanly.
        // Safety: pid is valid for the duration of this call; SIGTERM is benign
        // if the process has already exited (the signal is silently dropped).
        unsafe {
            libc::kill(self.pid as libc::pid_t, libc::SIGTERM);
        }

        match tokio::time::timeout(grace_period, self.child.wait()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(SandboxError::SpawnFailed {
                message: format!("error waiting for child after SIGTERM: {e}"),
            }),
            Err(_timeout) => {
                // Grace period elapsed — SIGKILL and reap.
                tracing::warn!(
                    pid = self.pid,
                    "child did not exit within grace period; sending SIGKILL"
                );
                self.force_kill()?;
                // Wait for the kernel to reap the process so no zombie is left.
                self.child
                    .wait()
                    .await
                    .map_err(|e| SandboxError::SpawnFailed {
                        message: format!("error reaping child after SIGKILL: {e}"),
                    })?;
                Ok(())
            }
        }
    }

    /// Sends SIGKILL to the child process immediately, without waiting.
    ///
    /// The child process will be terminated by the kernel, but this method
    /// returns before it has exited. Call `wait_for_exit` to reap the process
    /// if needed.
    pub fn force_kill(&mut self) -> Result<(), SandboxError> {
        // start_kill sends SIGKILL without blocking on process exit.
        self.child
            .start_kill()
            .map_err(|e| SandboxError::SpawnFailed {
                message: format!("failed to send SIGKILL to child process: {e}"),
            })
    }
}

type Start = Box<dyn FnOnce() + Send>;

/// Run `start` on the one thread every child is started from, and wait for it.
///
/// Linux takes a child's parent to be the thread that started it, not the
/// process: `PR_SET_PDEATHSIG`, and `bwrap --die-with-parent`, which asks for
/// the same, end the child as that thread ends. Tokio's threads come and go:
/// one whose task blocks in place gives its worker's place away, and ends once
/// it has been idle for ten seconds. This thread is made on first use and ends
/// only with the process, a crash included.
fn on_the_starting_thread<T: Send + 'static>(
    start: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<T> {
    static STARTS: Mutex<Option<mpsc::Sender<Start>>> = Mutex::new(None);

    let (answer, answered) = mpsc::sync_channel::<Result<T, Box<dyn Any + Send>>>(1);
    // A panic is the caller's: here it would end every child started so far.
    let start: Start = Box::new(move || {
        let _ = answer.send(catch_unwind(AssertUnwindSafe(start)));
    });
    {
        let mut starts = STARTS.lock().unwrap_or_else(PoisonError::into_inner);
        let queue = match starts.take() {
            Some(queue) => queue,
            None => {
                let (queue, waiting) = mpsc::channel::<Start>();
                std::thread::Builder::new()
                    .name("program-starter".into())
                    .spawn(move || waiting.into_iter().for_each(|start| start()))?;
                queue
            }
        };
        let sent = starts.insert(queue).send(start);
        sent.expect("the starting thread lasts as long as the process");
    }
    match answered
        .recv()
        .expect("the starting thread answers every start")
    {
        Ok(started) => Ok(started),
        Err(panic) => resume_unwind(panic),
    }
}

/// Best-effort cleanup for a child that failed before the sandbox stored its
/// process handle. The caller keeps and returns the original startup error.
pub async fn cleanup_failed_startup_process(
    mut process: ChildProcessManager,
    grace_period: Duration,
    context: &'static str,
) {
    if let Err(error) = process.graceful_shutdown(grace_period).await {
        tracing::warn!(error = %error, "{context}");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sleep_command(secs: u64) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg(secs.to_string());
        cmd
    }

    fn true_command() -> tokio::process::Command {
        tokio::process::Command::new("true")
    }

    // -- Spawn ----------------------------------------------------------------

    #[tokio::test]
    async fn spawn_produces_different_pid_from_host() {
        let mut mgr = ChildProcessManager::spawn(sleep_command(60)).expect("spawn should succeed");

        // The child must be a different process.
        assert_ne!(
            mgr.pid(),
            std::process::id(),
            "child PID should differ from host PID"
        );

        // Clean up.
        mgr.force_kill().ok();
        mgr.wait_for_exit().await.ok();
    }

    #[tokio::test]
    async fn pid_is_nonzero() {
        let mut mgr = ChildProcessManager::spawn(sleep_command(60)).expect("spawn should succeed");

        assert_ne!(mgr.pid(), 0, "PID should be nonzero");

        mgr.force_kill().ok();
        mgr.wait_for_exit().await.ok();
    }

    // -- Running state --------------------------------------------------------

    #[tokio::test]
    async fn is_running_true_for_live_child() {
        let mut mgr = ChildProcessManager::spawn(sleep_command(60)).expect("spawn should succeed");

        assert!(
            mgr.is_running(),
            "child should be running immediately after spawn"
        );

        mgr.force_kill().ok();
        mgr.wait_for_exit().await.ok();
    }

    #[tokio::test]
    async fn is_running_false_after_exit() {
        let mut mgr = ChildProcessManager::spawn(true_command()).expect("spawn should succeed");

        // `true` exits immediately — wait for it, then check.
        mgr.wait_for_exit()
            .await
            .expect("wait_for_exit should succeed");

        assert!(
            !mgr.is_running(),
            "is_running should be false after child exits"
        );
    }

    // -- Wait -----------------------------------------------------------------

    #[tokio::test]
    async fn wait_for_exit_returns_on_child_completion() {
        let mut mgr = ChildProcessManager::spawn(true_command()).expect("spawn should succeed");

        let status = mgr
            .wait_for_exit()
            .await
            .expect("wait_for_exit should succeed");

        // `true` exits with code 0.
        assert!(status.success(), "expected successful exit from `true`");
    }

    // -- Graceful shutdown ----------------------------------------------------

    #[tokio::test]
    async fn graceful_shutdown_terminates_child() {
        let mut mgr = ChildProcessManager::spawn(sleep_command(60)).expect("spawn should succeed");

        assert!(mgr.is_running(), "child should be running before shutdown");

        mgr.graceful_shutdown(Duration::from_secs(5))
            .await
            .expect("graceful_shutdown should succeed");

        assert!(
            !mgr.is_running(),
            "child should no longer be running after shutdown"
        );
    }

    #[tokio::test]
    async fn graceful_shutdown_is_idempotent() {
        let mut mgr = ChildProcessManager::spawn(sleep_command(60)).expect("spawn should succeed");

        mgr.graceful_shutdown(Duration::from_secs(5))
            .await
            .expect("first graceful_shutdown should succeed");

        // A second call on an already-terminated child must also succeed.
        mgr.graceful_shutdown(Duration::from_secs(5))
            .await
            .expect("second graceful_shutdown should succeed silently");
    }

    // -- Force kill -----------------------------------------------------------

    #[tokio::test]
    async fn force_kill_terminates_child() {
        let mut mgr = ChildProcessManager::spawn(sleep_command(60)).expect("spawn should succeed");

        mgr.force_kill().expect("force_kill should succeed");

        // Reap the process and verify it exited.
        mgr.wait_for_exit()
            .await
            .expect("wait_for_exit should succeed after SIGKILL");

        assert!(
            !mgr.is_running(),
            "child should not be running after force kill"
        );
    }

    // -- The thread and the process a program was started from ----------------

    /// A program that says it has started and then runs for a minute.
    #[cfg(target_os = "linux")]
    fn programs_that_go_on() -> Vec<tokio::process::Command> {
        use std::process::Stdio;
        let mut programs = vec![sleep_command(60)];
        // Bubblewrap asks Linux to end it with its parent too.
        if crate::probe_host().is_ok() {
            let mut sandboxed = tokio::process::Command::new(crate::find_bwrap().unwrap());
            sandboxed
                .args(["--unshare-all", "--die-with-parent", "--ro-bind", "/", "/"])
                .args(["--proc", "/proc", "sleep", "60"]);
            programs.push(sandboxed);
        }
        for program in &mut programs {
            program.stdout(Stdio::null()).stderr(Stdio::null());
        }
        programs
    }

    /// Whether `pid` is a process that has not exited.
    #[cfg(target_os = "linux")]
    fn is_live(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| Some(stat.rsplit_once(") ")?.1.starts_with(['Z', 'X'])))
            == Some(false)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_goes_on_after_the_thread_that_asked_for_it_ends() {
        /// Says so as the thread it belongs to ends.
        struct Ending(std::sync::mpsc::Sender<()>);
        impl Drop for Ending {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        thread_local! {
            static ENDING: std::cell::RefCell<Option<Ending>> = const { std::cell::RefCell::new(None) };
        }

        // Tokio ends an idle thread after ten seconds unless told otherwise.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_keep_alive(Duration::from_millis(50))
            .enable_all()
            .build()
            .unwrap();
        for program in programs_that_go_on() {
            let shown = format!("{:?}", program.as_std());
            let (ending, ended) = std::sync::mpsc::channel();
            let started = runtime.spawn(async move {
                // As storage does: the thread gives its place away for the
                // read, and is left without one once this task waits.
                tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(50)));
                ENDING.set(Some(Ending(ending)));
                ChildProcessManager::spawn(program).unwrap()
            });
            let mut program = runtime.block_on(started).unwrap();
            ended
                .recv_timeout(Duration::from_secs(30))
                .expect("the thread that asked for the program ends");
            // The signal is sent as the thread ends, so it needs no more
            // than a moment to show.
            std::thread::sleep(Duration::from_millis(300));
            assert!(program.is_running(), "ended with its thread: {shown}");
            runtime
                .block_on(program.graceful_shutdown(Duration::from_secs(5)))
                .unwrap();
        }
    }

    /// Runs itself again as the process that starts the programs, and kills
    /// that process as a crash would, with nothing of it left to clean up.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_ends_with_the_process_that_started_it() {
        use std::io::{BufRead, BufReader};

        const STARTS_PROGRAMS: &str = "SWAGE_TEST_STARTS_PROGRAMS";
        if std::env::var_os(STARTS_PROGRAMS).is_some() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let programs: Vec<_> = programs_that_go_on()
                .into_iter()
                .map(|program| ChildProcessManager::spawn(program).unwrap())
                .collect();
            for program in &programs {
                println!("started {}", program.pid());
            }
            println!("all started");
            loop {
                std::thread::park();
            }
        }

        let mut starter = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("process::tests::a_program_ends_with_the_process_that_started_it")
            .env(STARTS_PROGRAMS, "1")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let started: Vec<u32> = BufReader::new(starter.stdout.take().unwrap())
            .lines()
            .map(Result::unwrap)
            .take_while(|line| line != "all started")
            .filter_map(|line| line.split_once("started ")?.1.parse().ok())
            .collect();
        assert!(!started.is_empty());
        assert!(started.iter().all(|pid| is_live(*pid)));

        starter.kill().unwrap();
        starter.wait().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while started.iter().any(|pid| is_live(*pid)) {
            assert!(
                std::time::Instant::now() < deadline,
                "programs went on after the process that started them: {started:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[tokio::test]
    async fn a_program_that_cannot_be_started_stops_no_other_from_starting() {
        let missing = tokio::process::Command::new("/nonexistent/program");
        let error = ChildProcessManager::spawn(missing).err().unwrap();
        assert!(error.to_string().contains("failed to spawn"), "{error}");

        let mut program = ChildProcessManager::spawn(true_command()).unwrap();
        assert!(program.wait_for_exit().await.unwrap().success());
    }
}
