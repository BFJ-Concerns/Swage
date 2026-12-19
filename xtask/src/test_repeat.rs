//! Repeat a filtered Rust test alongside the gate's SQLite tests, which
//! exercise concurrent file creation, database writes and task scheduling.
use std::{collections::BTreeMap, env, num::NonZeroUsize, path::Path, process::Command};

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
    if filter.is_empty() || filter.contains('/') || args.next().is_some() {
        return Err(usage.into());
    }
    let disk = env::var_os("SWAGE_TEST_SCRATCH_DIR")
        .map_or(super::cargo_target_directory()?, std::path::PathBuf::from);
    let ram = env::var_os("SWAGE_REPEAT_TMPDIR")
        .map_or_else(|| "/dev/shm".into(), std::path::PathBuf::from);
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
    // A full nextest queue of ordinary reads and writes keeps the gate's
    // parallelism without making every sample wait for a store upgrade.
    let load = "package(=swage-storage) & test(/^sqlite::(turn|thread|session|message|tool_call|approval)::/)";
    let selection = format!("test(/{filter}/) | ({load})");
    let mut failed = false;
    for (root, kind) in [(disk, first), (ram, second)] {
        let tmp = tempfile::tempdir_in(&root)?;
        println!("Running {filter} on {kind} under {}", root.display());
        let output = Command::new("cargo")
            .args([
                "nextest",
                "run",
                "--workspace",
                "--profile",
                "ci",
                "-E",
                &selection,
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
            .env("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1")
            .env("TMPDIR", tmp.path())
            .env("SWAGE_TEST_SCRATCH_DIR", tmp.path())
            .stderr(std::process::Stdio::inherit())
            .output()?;
        // Nextest reserves 100 for failed tests. Build and runner errors
        // cannot be used as observations of a test.
        match output.status.code() {
            Some(0) => (),
            Some(100) => failed = true,
            _ => return Err(format!("nextest exited with {}", output.status).into()),
        }
        let results = tally(std::str::from_utf8(&output.stdout)?, &pattern)?;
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

fn tally(events: &str, pattern: &regex::Regex) -> Result<BTreeMap<String, (usize, usize)>> {
    let mut counts = BTreeMap::new();
    for line in events.lines() {
        let event: serde_json::Value = serde_json::from_str(line)?;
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
    fn repetitions_count_terminal_events_per_binary_without_load_tests() {
        let events = r#"{"type":"suite","event":"started"}
{"type":"test","event":"started","name":"a@stress-0$chosen"}
{"type":"test","event":"failed","name":"a@stress-0$chosen"}
{"type":"test","event":"ok","name":"a@stress-1$chosen"}
{"type":"test","event":"ok","name":"b@stress-0$chosen"}
{"type":"test","event":"ignored","name":"b@stress-1$chosen"}
{"type":"test","event":"ok","name":"chosen@stress-0$other"}"#;
        let counts = tally(events, &regex::Regex::new("^chosen$").unwrap()).unwrap();
        assert_eq!(
            counts,
            BTreeMap::from([("a::chosen".into(), (1, 2)), ("b::chosen".into(), (0, 1))])
        );
    }
}
