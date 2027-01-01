//! Runs `test-lib` and `test-integration` over a small workspace of their
//! own, with the real runners, and sees which tests ran and what was built.
#![allow(clippy::unwrap_used)]

use std::{
    env, fs,
    process::{Command, Output},
};

/// Each test of the workspace leaves a file named for itself.
const LIBRARY: &str = r#"
#[cfg(test)]
mod tests {
    fn ran(name: &str) {
        let marks = std::path::PathBuf::from(std::env::var_os("MARKS").unwrap());
        std::fs::write(marks.join(format!("{}-{name}", env!("CARGO_PKG_NAME"))), "").unwrap();
    }
    #[test]
    fn first() {
        ran("first");
    }
    #[test]
    fn second() {
        ran("second");
    }
    #[test]
    fn third() {
        ran("third");
    }
}
"#;

struct Workspace(tempfile::TempDir);

impl Workspace {
    /// Two packages with tests of the same names. They share a dependency and
    /// only one asks for its feature, so a build for either package alone
    /// differs from the workspace's. One bears the name whose feature the gate
    /// turns on.
    fn new() -> Self {
        let workspace = Self(tempfile::tempdir().unwrap());
        workspace.write(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"shared\", \"swage-codex\", \"other\"]\n",
        );
        workspace.package("shared", "[features]\nextra = []\n", "");
        workspace.package(
            "swage-codex",
            "[features]\nfake-app-server = []\n[dependencies]\nshared = { path = \"../shared\" }\n",
            LIBRARY,
        );
        workspace.package(
            "other",
            "[dependencies]\nshared = { path = \"../shared\", features = [\"extra\"] }\n",
            LIBRARY,
        );
        for package in ["swage-codex", "other"] {
            workspace.write(&format!("{package}/tests/integration.rs"), LIBRARY);
        }
        fs::create_dir(workspace.0.path().join("marks")).unwrap();
        workspace
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.0.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn package(&self, name: &str, manifest: &str, source: &str) {
        self.write(
            &format!("{name}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{manifest}"
            ),
        );
        self.write(&format!("{name}/src/lib.rs"), source);
    }

    fn command(&self, program: &str, runner: &str) -> Command {
        let mut command = Command::new(program);
        // The run this test belongs to must not choose a profile, a filter or
        // a directory for the one inside it.
        for (name, _) in env::vars_os() {
            if name.to_string_lossy().starts_with("NEXTEST") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(self.0.path())
            .env("CARGO_TARGET_DIR", self.0.path().join("target"))
            .env("CARGO_TERM_COLOR", "never")
            .env("MARKS", self.0.path().join("marks"))
            .env("SWAGE_TEST_RUNNER", runner);
        command
    }

    /// Run one of xtask's commands, and say which tests it ran.
    fn run(&self, runner: &str, args: &[&str]) -> (Output, Vec<String>) {
        let output = self
            .command(env!("CARGO_BIN_EXE_xtask"), runner)
            .args(args)
            .output()
            .unwrap();
        let mut ran = Vec::new();
        for mark in fs::read_dir(self.0.path().join("marks")).unwrap() {
            let mark = mark.unwrap();
            ran.push(mark.file_name().into_string().unwrap());
            fs::remove_file(mark.path()).unwrap();
        }
        ran.sort();
        (output, ran)
    }
}

fn compiled(output: &Output) -> bool {
    String::from_utf8_lossy(&output.stderr).contains("Compiling")
}

#[test]
fn a_few_tests_of_one_package_run_from_the_build_the_gate_made() {
    // Under `cargo test` nextest may not be installed.
    if env::var_os("NEXTEST").is_none() {
        eprintln!("skipped: run under cargo-nextest");
        return;
    }
    let workspace = Workspace::new();
    let gate = workspace
        .command("cargo", "nextest")
        .args(["nextest", "run", "--workspace", "--no-run"])
        .args(["--features", "swage-codex/fake-app-server"])
        .output()
        .unwrap();
    assert!(gate.status.success() && compiled(&gate), "{gate:?}");

    let integration = "test-integration";
    let cases: [(&[&str], &[&str]); 6] = [
        (
            &["test-lib", "swage-codex", "first", "second"],
            &["swage-codex-first", "swage-codex-second"],
        ),
        (
            &["test-lib", "other", "-E", "test(/first|third/)"],
            &["other-first", "other-third"],
        ),
        (
            &[
                "test-lib",
                "other",
                "-Etest(first)",
                "--filterset=test(second)",
            ],
            &["other-first", "other-second"],
        ),
        (
            &["test-lib", "other"],
            &["other-first", "other-second", "other-third"],
        ),
        (
            &[integration, "other", "integration", "first", "third"],
            &["other-first", "other-third"],
        ),
        (
            &[
                integration,
                "swage-codex",
                "integration",
                "--",
                "--exact",
                "tests::second",
            ],
            &["swage-codex-second"],
        ),
    ];
    for (args, expected) in cases {
        let (output, ran) = workspace.run("nextest", args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(ran, expected, "{args:?}");
        assert!(!compiled(&output), "{args:?} built again: {output:?}");
    }

    // A name that matches nothing is not a pass.
    let (output, ran) = workspace.run("nextest", &["test-lib", "other", "first|second"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(ran.is_empty(), "{ran:?}");
}

#[test]
fn without_nextest_several_names_still_choose_the_tests() {
    let workspace = Workspace::new();
    let (output, ran) = workspace.run("cargo", &["test-lib", "other", "first", "second"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(ran, ["other-first", "other-second"]);

    let (output, ran) = workspace.run("cargo", &["test-lib", "other", "-E", "test(first)"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(ran.is_empty(), "{ran:?}");
}
