//! Repeat the gate's Rust workspace tests. Only reporting is filtered, so
//! a narrow pattern still sees the same neighbours and parallelism.
use std::{
    collections::BTreeMap,
    env,
    io::{BufRead, BufReader},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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
    let pattern = regex::Regex::new(&filter)?;
    super::setup()?;
    let mut failed = false;
    for (root, kind) in [(disk, first), (ram, second)] {
        let tmp = tempfile::tempdir_in(&root)?;
        println!("Running {filter} on {kind} under {}", root.display());
        let mut child = repeat_command(tmp.path(), count).spawn()?;
        // A long run emits two or more events for every workspace test
        // per iteration. Keep only the selected counters in memory.
        let events = child.stdout.take().expect("piped nextest events");
        let results = tally(BufReader::new(events), &pattern);
        let status = child.wait()?;
        let results = results?;
        // Nextest reserves 100 for failed tests. Build and runner errors
        // cannot be used as observations of a test.
        match status.code() {
            Some(0) => (),
            Some(100) => failed = true,
            _ => return Err(format!("nextest exited with {status}").into()),
        }
        if results.is_empty() {
            return Err(format!("no active tests matched {filter}").into());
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
    let mut command = super::workspace_tests();
    command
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
        .env("SWAGE_TEST_SCRATCH_DIR", tmp)
        .stdout(Stdio::piped());
    command
}

fn tally(events: impl BufRead, pattern: &regex::Regex) -> Result<BTreeMap<String, (usize, usize)>> {
    let mut counts = BTreeMap::new();
    for line in events.lines() {
        let event: serde_json::Value = serde_json::from_str(&line?)?;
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
    fn repeat_schedules_the_entire_gate_without_retries() {
        let command = repeat_command(Path::new("test-root"), NonZeroUsize::new(3).unwrap());
        let args: Vec<_> = command.get_args().collect();
        let gate = crate::workspace_tests();
        let gate_args: Vec<_> = gate.get_args().collect();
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
