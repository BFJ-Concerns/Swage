//! Repeat the gate's Rust workspace tests. Only reporting is filtered, so
//! a narrow pattern still sees the same neighbours and parallelism.
use std::{
    collections::BTreeMap,
    env,
    io::{BufRead, BufReader},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

use super::Result;

fn filesystem(path: &Path) -> Result<String> {
    let output = Command::new("stat")
        .args(["-f", "-c", "%T", "--"])
        .arg(path)
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let usage = "usage: just test-repeat <filter> <positive count>";
    let filter = args.next().ok_or(usage)?;
    let count: NonZeroUsize = args.next().ok_or(usage)?.parse().map_err(|_| usage)?;
    if filter.is_empty() || args.next().is_some() {
        return Err(usage.into());
    }
    // Chromium adds a profile directory and SingletonSocket below TMPDIR.
    // A worktree's target directory can exhaust the Unix socket path limit.
    let disk = env::var_os("SWAGE_TEST_SCRATCH_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        })
        .or_else(|| env::home_dir().map(|home| home.join(".cache")))
        .ok_or("set SWAGE_TEST_SCRATCH_DIR to a short writable directory")?;
    let ram = env::var_os("SWAGE_REPEAT_TMPDIR").map_or_else(|| "/dev/shm".into(), PathBuf::from);
    std::fs::create_dir_all(&disk)?;
    let first = filesystem(&disk)?;
    let second = filesystem(&ram)?;
    if first == second {
        return Err(format!(
            "both temporary roots use {first}, set SWAGE_REPEAT_TMPDIR to a different filesystem"
        )
        .into());
    }
    for root in [&disk, &ram] {
        check_scripts_run(root)?;
    }
    let pattern = regex::Regex::new(&filter)?;
    super::setup()?;
    measure(&[(disk, first), (ram, second)], &pattern, count, |tmp| {
        repeat_command(tmp, count)
    })
}

/// Refuse a root mounted without leave to run programs: tests that write a
/// script and run it fail there whatever the filter selects.
fn check_scripts_run(root: &Path) -> Result<()> {
    let directory = tempfile::tempdir_in(root)?;
    let script = directory.path().join("runs");
    std::fs::write(&script, "#!/bin/sh\n")?;
    let mut permissions = std::fs::metadata(&script)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o700);
    std::fs::set_permissions(&script, permissions)?;
    let ran = Command::new(&script).status();
    if !ran.as_ref().is_ok_and(ExitStatus::success) {
        let problem = match ran {
            Ok(status) => status.to_string(),
            Err(error) => error.to_string(),
        };
        return Err(format!(
            "a script cannot be run under {} ({problem}), so tests that write one and run it \
             would fail there: choose another directory with SWAGE_TEST_SCRATCH_DIR or \
             SWAGE_REPEAT_TMPDIR",
            root.display()
        )
        .into());
    }
    Ok(())
}

/// Run the command once with its temporary directory on each root, and
/// report the tests `pattern` selects. A failed test, selected or not, fails
/// the whole only once every root has been measured.
fn measure(
    roots: &[(PathBuf, String)],
    pattern: &regex::Regex,
    count: NonZeroUsize,
    command: impl Fn(&Path) -> Command,
) -> Result<()> {
    let mut failed = false;
    for (root, kind) in roots {
        let tmp = tempfile::tempdir_in(root)?;
        println!("Running {pattern} on {kind} under {}", root.display());
        let mut child = command(tmp.path()).stdout(Stdio::piped()).spawn()?;
        // A long run emits two or more events for every workspace test
        // per iteration. Keep only the selected counters in memory.
        let mut events = BufReader::new(child.stdout.take().expect("piped nextest events"));
        let results = tally(&mut events, pattern);
        // Read on past an event that made no sense, so that nextest ends its
        // own way and its ending can be reported.
        std::io::copy(&mut events, &mut std::io::sink())?;
        let status = child.wait()?;
        // Nextest reserves 100 for failed tests. Build and runner errors
        // cannot be used as observations of a test, and one that ended
        // part-way through an event leaves the rest of it unwritten.
        match status.code() {
            Some(0) => (),
            Some(100) => failed = true,
            _ => return Err(format!("nextest did not finish its tests: {status}").into()),
        }
        let results = results?;
        if results.is_empty() {
            return Err(format!("no active tests matched {pattern}").into());
        }
        for (name, (failures, runs)) in results {
            if runs != count.get() {
                return Err(format!("incomplete run for {name}: {runs} of {count}").into());
            }
            println!("{kind} {name}: {failures}/{runs} failures");
        }
    }
    if failed {
        return Err("tests failed during repetition (including load tests)".into());
    }
    Ok(())
}

fn repeat_command(tmp: &Path, count: NonZeroUsize) -> Command {
    let gate = super::workspace_tests();
    // Nextest is sent a stop when this process dies, however it dies, and
    // ends the tests it started. Without that it would go on at full load
    // until it next wrote a result and found nobody reading.
    let mut command = Command::new("setpriv");
    command
        .args(["--pdeathsig", "TERM", "--"])
        .arg(gate.get_program())
        .args(gate.get_args())
        .args([
            "--no-fail-fast",
            "--retries",
            "0",
            "--stress-count",
            &count.to_string(),
            "--message-format",
            "libtest-json",
            "--status-level",
            "fail",
        ])
        .env_remove("SWAGE_HOME")
        .env("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1")
        .env("TMPDIR", tmp)
        .env("SWAGE_TEST_SCRATCH_DIR", tmp);
    command
}

fn tally(events: impl BufRead, pattern: &regex::Regex) -> Result<BTreeMap<String, (usize, usize)>> {
    let mut counts = BTreeMap::new();
    for line in events.lines() {
        let event: serde_json::Value = serde_json::from_str(&line?)
            .map_err(|error| format!("an event of nextest's could not be read: {error}"))?;
        if event["type"] != "test" || !matches!(event["event"].as_str(), Some("ok" | "failed")) {
            continue;
        }
        // Nextest qualifies each test with its binary and stress iteration.
        let (prefix, test) = event["name"]
            .as_str()
            .and_then(|name| name.split_once('$'))
            .ok_or("missing nextest test name")?;
        if pattern.is_match(test) {
            let binary = prefix.split('@').next().unwrap_or(prefix);
            let (failed, runs) = counts.entry(format!("{binary}::{test}")).or_insert((0, 0));
            *runs += 1;
            *failed += usize::from(event["event"] == "failed");
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_schedules_the_entire_gate_without_retries_under_its_root() {
        let command = repeat_command(Path::new("test-root"), NonZeroUsize::new(3).unwrap());
        let args: Vec<_> = command.get_args().collect();
        let gate = crate::workspace_tests();
        let gate_args: Vec<_> = ["--pdeathsig", "TERM", "--"]
            .map(AsRef::as_ref)
            .into_iter()
            .chain([gate.get_program()])
            .chain(gate.get_args())
            .collect();
        assert!(args.starts_with(&gate_args));
        assert_eq!(
            &args[gate_args.len()..],
            [
                "--no-fail-fast",
                "--retries",
                "0",
                "--stress-count",
                "3",
                "--message-format",
                "libtest-json",
                "--status-level",
                "fail"
            ]
        );
        for name in ["TMPDIR", "SWAGE_TEST_SCRATCH_DIR"] {
            assert!(
                command
                    .get_envs()
                    .any(|env| env == (name.as_ref(), Some("test-root".as_ref()))),
                "{name} puts the tests' files on the filesystem measured"
            );
        }
    }

    /// Measure a stand-in for nextest on two roots, and say which of them it
    /// was run under.
    fn measured(script: &str) -> (Result<()>, Vec<bool>) {
        let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let log = tempfile::NamedTempFile::new().unwrap();
        let result = measure(
            &roots
                .each_ref()
                .map(|root| (root.path().to_owned(), "a filesystem".to_owned())),
            &regex::Regex::new("^chosen$").unwrap(),
            NonZeroUsize::MIN,
            |tmp| {
                let mut command = Command::new("sh");
                command
                    .args(["-c", &format!("echo \"$1\" >> \"$2\"; {script}"), "sh"])
                    .arg(tmp)
                    .arg(log.path());
                command
            },
        );
        let ran = std::fs::read_to_string(log.path()).unwrap();
        let measured = roots
            .iter()
            .map(|root| ran.contains(root.path().to_str().unwrap()))
            .collect();
        for root in &roots {
            assert_eq!(
                std::fs::read_dir(root.path()).unwrap().count(),
                0,
                "nothing is left behind"
            );
        }
        (result, measured)
    }

    const CHOSEN_PASSES: &str = r#"echo '{"type":"test","event":"ok","name":"a@stress-0$chosen"}'"#;

    #[test]
    fn a_failed_neighbour_fails_the_run_after_both_roots_are_measured() {
        let (result, measured) = measured(&format!(
            "{CHOSEN_PASSES}; {}; exit 100",
            r#"echo '{"type":"test","event":"failed","name":"a@stress-0$other"}'"#
        ));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("tests failed during repetition")
        );
        assert_eq!(measured, [true, true]);
    }

    #[test]
    fn a_runner_killed_part_way_through_an_event_is_reported_as_killed() {
        let (result, _) = measured(r#"printf '{"type":"te'; kill -KILL $$"#);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("signal: 9"), "{error}");
    }

    #[test]
    fn a_directory_that_can_run_a_script_is_accepted() {
        check_scripts_run(tempfile::tempdir().unwrap().path()).unwrap();
    }

    #[test]
    fn repetitions_count_terminal_events_per_binary_without_load_tests() {
        let events = r#"{"type":"suite","event":"started"}
{"type":"test","event":"started","name":"a@stress-0$chosen"}
{"type":"test","event":"failed","name":"a@stress-0$chosen"}
{"type":"test","event":"ok","name":"a@stress-1$chosen"}
{"type":"test","event":"ok","name":"b@stress-0$chosen"}
{"type":"test","event":"ignored","name":"b@stress-1$chosen"}
{"type":"test","event":"failed","name":"chosen@stress-0$other"}"#;
        let counts = tally(events.as_bytes(), &regex::Regex::new("^chosen$").unwrap()).unwrap();
        assert_eq!(
            counts,
            BTreeMap::from([("a::chosen".into(), (1, 2)), ("b::chosen".into(), (0, 1))])
        );
    }
}
