//! Run a few tests of one package from the build the gate makes.
//!
//! Cargo settles the features of shared dependencies over the packages it is
//! asked for, so `-p <package>` asks for a build that no other package's tests
//! and no gate can use. Selecting the whole workspace, with the gate's
//! features, gives the gate's build; a filter then keeps the run to the
//! package.
use std::process::Command;

use super::{Result, TEST_FEATURES, TestRunner, run_command, test_runner, workspace_nextest};

pub fn test_lib(mut args: impl Iterator<Item = String>) -> Result<()> {
    let package = args
        .next()
        .ok_or("usage: cargo run -p xtask -- test-lib <package> [filter...]")?;
    run(&package, None, args.collect())
}

pub fn test_integration(mut args: impl Iterator<Item = String>) -> Result<()> {
    let usage = "usage: cargo run -p xtask -- test-integration <package> <test-target> [filter...]";
    let package = args.next().ok_or(usage)?;
    let target = args.next().ok_or(usage)?;
    run(&package, Some(&target), args.collect())
}

/// Run what `filters` choose of the package's library tests, or of the
/// integration test target named.
fn run(package: &str, target: Option<&str>, filters: Vec<String>) -> Result<()> {
    let tests = match target {
        None => format!("{package} library tests"),
        Some(target) => format!("{package} integration test target {target}"),
    };
    let matching = if filters.is_empty() {
        String::new()
    } else {
        format!(" matching {}", filters.join(" "))
    };
    let command = match test_runner()? {
        TestRunner::Nextest => nextest(package, target, filters)?,
        TestRunner::Cargo => cargo_test(package, target, filters)?,
    };
    run_command(&format!("Running {tests}{matching}"), command)
}

fn nextest(package: &str, target: Option<&str>, filters: Vec<String>) -> Result<Command> {
    let mut command = workspace_nextest();
    let mut chosen = format!("package(={package})");
    match target {
        None => {
            command.arg("--lib");
            chosen.push_str(" & kind(=lib)");
        }
        Some(target) => {
            command.args(["--test", target]);
            chosen.push_str(&format!(" & kind(=test) & binary(={target})"));
        }
    }
    let (filtersets, others) = take_filtersets(filters)?;
    if !filtersets.is_empty() {
        // Nextest runs what any one of its filtersets matches, so the
        // caller's are joined to the package's here; beside it they would
        // add to the whole package instead of choosing from it.
        chosen.push_str(&format!(" & (({}))", filtersets.join(") | (")));
    }
    command.args(["--filterset", &chosen]).args(others);
    Ok(command)
}

/// Plain `cargo test` has no filter by package, so it selects the package and
/// builds its dependencies for it alone.
fn cargo_test(package: &str, target: Option<&str>, filters: Vec<String>) -> Result<Command> {
    let (filtersets, names) = take_filtersets(filters)?;
    if !filtersets.is_empty() {
        return Err("a filterset (-E) needs cargo-nextest: set SWAGE_TEST_RUNNER=nextest, or name the tests instead".into());
    }
    let mut command = Command::new("cargo");
    command.args(["test", "-p", package]);
    match target {
        None => command.arg("--lib"),
        Some(target) => command.args(["--test", target]),
    };
    if package == "swage-codex" {
        command.args(["--features", TEST_FEATURES]);
    }
    // Cargo itself takes one name; the test program takes any number.
    command
        .arg("--")
        .args(names.into_iter().filter(|name| name != "--"));
    Ok(command)
}

/// Separate nextest's filtersets from the other arguments, which keep their
/// order. What follows `--` is for the test program and is left alone.
fn take_filtersets(args: Vec<String>) -> Result<(Vec<String>, Vec<String>)> {
    let mut filtersets = Vec::new();
    let mut others = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            others.push(arg);
            others.extend(args);
            break;
        }
        if arg == "-E" || arg == "--filterset" {
            filtersets.push(args.next().ok_or(format!("missing value after {arg}"))?);
        } else if let Some(joined) = arg
            .strip_prefix("--filterset=")
            .or_else(|| arg.strip_prefix("-E"))
        {
            filtersets.push(joined.strip_prefix('=').unwrap_or(joined).to_owned());
        } else {
            others.push(arg);
        }
    }
    Ok((filtersets, others))
}
