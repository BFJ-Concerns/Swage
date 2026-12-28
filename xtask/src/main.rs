mod changelog;
mod estate_leakage;
mod release_check;
#[cfg(unix)]
mod test_repeat;
mod tracker_tags;

use std::{
    env,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use changelog::{check_changelog_entries, gather_changelog};
use estate_leakage::{check_configured_estate_leakage, check_estate_leakage};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tracker_tags::check_tracker_tags;

const APP_PACKAGE: &str = "swage-gateway";
const BINARY_NAME: &str = "swage";
const FRONTEND_DIR: &str = "frontend";
const FRONTEND_SRC_DIR: &str = "frontend/src";
const DESKTOP_DIR: &str = "desktop";
const FRONTEND_DIST_INDEX: &str = "frontend/dist/index.html";
// The stamps record a SHA-256 digest of a build's inputs so an unchanged
// install is skipped; it detects change and guards nothing.
const FRONTEND_DEPS_STAMP: &str = "target/xtask/frontend-deps.sha256";
const FRONTEND_RELEASE_STAMP: &str = "target/xtask/frontend-release.sha256";
const DESKTOP_DEPS_STAMP: &str = "target/xtask/desktop-deps.sha256";
const TARGET_MAX_SIZE_MB_ARG: &str = "50000";
const TARGET_MAX_SIZE_BYTES: u64 = 50_000 * 1024 * 1024;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    let started = Instant::now();
    let result = run();
    print_stage_timings(started.elapsed());
    if let Err(error) = result {
        eprintln!("error: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// How long each command the run started took, in the order they ran, so a
/// gate's log says where its time went.
static STAGE_TIMINGS: Mutex<Vec<(String, Duration, bool)>> = Mutex::new(Vec::new());

fn record_stage_timing(label: &str, elapsed: Duration, succeeded: bool) {
    let mut timings = STAGE_TIMINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    timings.push((label.to_owned(), elapsed, succeeded));
}

/// Prints the timings once a run has started more than one command; a single
/// command's time is already on its own closing line.
fn print_stage_timings(total: Duration) {
    let timings = STAGE_TIMINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if timings.len() < 2 {
        return;
    }
    println!("==> Time taken");
    for (label, elapsed, succeeded) in timings.iter() {
        let outcome = if *succeeded { "" } else { "  (failed)" };
        println!("    {:>8}  {label}{outcome}", format_elapsed(*elapsed));
    }
    println!("    {:>8}  total", format_elapsed(total));
}

fn format_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    format!("{}m{:02}s", seconds / 60, seconds % 60)
}

fn run() -> Result<()> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("setup") => setup(),
        Some("build-dev") => {
            let options = BuildDevOptions::parse(args)?;
            build_dev(&options).map(|_| ())
        }
        Some("dev") => {
            let options = DevOptions::parse(args)?;
            dev(&options)
        }
        Some("fmt") => fmt(),
        Some("fmt-check") => fmt_check(),
        Some("check") => check(),
        Some("check-gate") => check_gate(),
        Some("check-tracker-tags") => check_tracker_tags(),
        Some("check-changelog-entries") => check_changelog_entries(),
        Some("gather-changelog") => gather_changelog(),
        Some("check-estate-leakage") => check_estate_leakage(),
        Some("check-design-tokens") => check_frontend_design_tokens(),
        Some("clippy") => clippy(),
        Some("test") => test(),
        Some("test-e2e") => browser_journeys(args),
        #[cfg(unix)]
        Some("test-repeat") => test_repeat::run(args),
        Some("test-lib") => test_lib(args),
        Some("test-integration") => test_integration(args),
        Some("verify" | "ci") => verify(),
        Some("check-release") => release_check::check_release(args),
        Some("assert-release-checked") => release_check::assert_release_checked(args),
        Some("check-upgrade") => release_check::check_upgrade(args),
        Some("record-release-data-root") => release_check::record_data_root(args),
        Some("sweep") => run_sweep(),
        Some("release" | "build") => {
            let options = ReleaseOptions::parse(args)?;
            release(&options).map(|_| ())
        }
        Some("install") => {
            let options = InstallOptions::parse(args)?;
            install(&options)
        }
        Some("-h" | "--help") | None => {
            print_help();
            Ok(())
        }
        Some(command) => Err(format!("unknown xtask command: {command}").into()),
    }
}

#[derive(Default)]
struct BuildDevOptions {
    embed_frontend: bool,
}

impl BuildDevOptions {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self::default();
        for arg in args {
            match arg.as_str() {
                "--embed-frontend" => options.embed_frontend = true,
                "-h" | "--help" => {
                    println!("Usage: cargo run -p xtask -- build-dev [--embed-frontend]");
                    std::process::exit(0);
                }
                _ => return Err(format!("unknown build-dev option: {arg}").into()),
            }
        }
        Ok(options)
    }
}

struct DevOptions {
    gateway_port: String,
    vite_host: String,
    vite_port: String,
}

impl DevOptions {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self {
            gateway_port: "3000".to_string(),
            vite_host: "0.0.0.0".to_string(),
            vite_port: "5173".to_string(),
        };

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--gateway-port" => {
                    options.gateway_port =
                        args.next().ok_or("missing value after --gateway-port")?;
                }
                "--vite-host" => {
                    options.vite_host = args.next().ok_or("missing value after --vite-host")?;
                }
                "--vite-port" => {
                    options.vite_port = args.next().ok_or("missing value after --vite-port")?;
                }
                "-h" | "--help" => {
                    println!(
                        "Usage: cargo run -p xtask -- dev [--gateway-port PORT] [--vite-host HOST] [--vite-port PORT]"
                    );
                    std::process::exit(0);
                }
                _ if arg.starts_with("--gateway-port=") => {
                    options.gateway_port = option_value(&arg).to_string();
                }
                _ if arg.starts_with("--vite-host=") => {
                    options.vite_host = option_value(&arg).to_string();
                }
                _ if arg.starts_with("--vite-port=") => {
                    options.vite_port = option_value(&arg).to_string();
                }
                _ => return Err(format!("unknown dev option: {arg}").into()),
            }
        }

        Ok(options)
    }
}

#[derive(Default)]
struct ReleaseOptions {
    force_frontend: bool,
}

impl ReleaseOptions {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self::default();
        for arg in args {
            match arg.as_str() {
                "--force-frontend" => options.force_frontend = true,
                "-h" | "--help" => {
                    println!("Usage: cargo run -p xtask -- release [--force-frontend]");
                    std::process::exit(0);
                }
                _ => return Err(format!("unknown release option: {arg}").into()),
            }
        }
        Ok(options)
    }
}

#[derive(Clone)]
struct InstallOptions {
    prefix: PathBuf,
    skip_frontend: bool,
    lan_mode: bool,
    host: Option<String>,
    port: Option<u16>,
}

impl InstallOptions {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self {
            prefix: home_dir()?.join(".local/bin"),
            skip_frontend: false,
            lan_mode: false,
            host: None,
            port: None,
        };

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--prefix" => {
                    options.prefix =
                        PathBuf::from(args.next().ok_or("missing value after --prefix")?);
                }
                "--skip-frontend" => options.skip_frontend = true,
                "--lan" => options.lan_mode = true,
                "--host" => {
                    options.host = Some(args.next().ok_or("missing value after --host")?);
                }
                "--port" => {
                    options.port = Some(args.next().ok_or("missing value after --port")?.parse()?);
                }
                "-h" | "--help" => {
                    println!(
                        "Usage: cargo run -p xtask -- install [--prefix DIR] [--skip-frontend] [--lan] [--host HOST] [--port PORT]"
                    );
                    std::process::exit(0);
                }
                _ if arg.starts_with("--prefix=") => {
                    options.prefix = PathBuf::from(option_value(&arg));
                }
                _ => return Err(format!("unknown install option: {arg}").into()),
            }
        }

        if (options.host.is_some() || options.port.is_some()) && !options.lan_mode {
            return Err(
                "--host and --port require --lan; the default installation stays loopback-only"
                    .into(),
            );
        }
        Ok(options)
    }

    fn with_missing_lan_defaults(&self, path: &Path) -> Result<Self> {
        let saved: Value = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Value::Null,
            Err(error) => return Err(error.into()),
        };
        let mut options = self.clone();
        // Initialise an unset LAN binding without forwarding an override for
        // a saved field. The CLI merges omitted fields with its persisted state.
        if options.host.is_none() && saved.get("host").is_none_or(Value::is_null) {
            options.host = Some("0.0.0.0".into());
        }
        if options.port.is_none() && saved.get("port").is_none_or(Value::is_null) {
            options.port = Some(3000);
        }
        Ok(options)
    }
}

fn setup() -> Result<()> {
    require_command("cargo")?;
    require_command("npm")?;
    require_command("node")?;
    install_frontend_deps_if_needed()?;
    Ok(())
}

/// Builds the debug gateway and returns the executable Cargo built.
fn build_dev(options: &BuildDevOptions) -> Result<PathBuf> {
    setup()?;

    if options.embed_frontend {
        build_frontend_release_if_needed(false)?;
    }
    build_gateway(Profile::Debug)
}

#[derive(Clone, Copy)]
enum Profile {
    Debug,
    Release,
}

/// Builds the gateway and returns the executable Cargo reports it built,
/// which sits under a target triple's directory when a build target is
/// configured, so no caller guesses its path.
fn build_gateway(profile: Profile) -> Result<PathBuf> {
    let (label, profile_args): (&str, &[&str]) = match profile {
        Profile::Debug => ("Building swage debug binary", &[]),
        Profile::Release => ("Building swage release binary", &["--release"]),
    };
    println!("==> {label}");
    let started = Instant::now();
    let built = (|| -> Result<PathBuf> {
        let mut build = command(
            "cargo",
            [
                "build",
                "-p",
                APP_PACKAGE,
                "--bin",
                BINARY_NAME,
                "--message-format=json-render-diagnostics",
            ],
        )
        .args(profile_args)
        .stdout(Stdio::piped())
        .spawn()?;
        let messages = build.stdout.take().expect("piped cargo messages");
        let binary = built_executable(io::BufReader::new(messages));
        let status = build.wait()?;
        if !status.success() {
            return Err(format!("{label} failed with {status}").into());
        }
        binary
    })();
    let elapsed = started.elapsed();
    record_stage_timing(label, elapsed, built.is_ok());
    println!("<== {label}: {}", format_elapsed(elapsed));
    let binary = built?;
    ensure_file(
        binary.as_path(),
        &format!("{label} produced no binary at {}", binary.display()),
    )?;
    println!("==> Built {}", binary.display());
    Ok(binary)
}

/// The gateway executable named in Cargo's JSON build messages.
fn built_executable(messages: impl io::BufRead) -> Result<PathBuf> {
    let mut executable = None;
    for line in messages.lines() {
        let message: Value = serde_json::from_str(&line?)?;
        if message["reason"] == "compiler-artifact"
            && message["target"]["name"] == BINARY_NAME
            && let Some(path) = message["executable"].as_str()
        {
            executable = Some(PathBuf::from(path));
        }
    }
    executable.ok_or_else(|| format!("cargo reported no {BINARY_NAME} executable").into())
}

/// Resolve Cargo's target directory through Cargo itself, including config and
/// the standard `CARGO_TARGET_DIR` override.
fn cargo_target_directory() -> Result<PathBuf> {
    let output = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version=1"])
        .output()?;
    if !output.status.success() {
        return Err(format!("cargo metadata failed with {}", output.status).into());
    }
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let directory = metadata
        .get("target_directory")
        .and_then(Value::as_str)
        .ok_or("cargo metadata omitted target_directory")?;
    Ok(PathBuf::from(directory))
}

struct CargoTargetPaths {
    root: PathBuf,
    debug_deps: PathBuf,
    debug_incremental: PathBuf,
}

fn cargo_target_paths(target_directory: PathBuf) -> CargoTargetPaths {
    CargoTargetPaths {
        debug_deps: target_directory.join("debug/deps"),
        debug_incremental: target_directory.join("debug/incremental"),
        root: target_directory,
    }
}

fn resolved_cargo_target_paths() -> Result<CargoTargetPaths> {
    Ok(cargo_target_paths(cargo_target_directory()?))
}

fn dev_gateway_command(binary: &Path, options: &DevOptions) -> Command {
    let mut gateway = Command::new(binary);
    gateway
        .env("SWAGE_DEV_FRONTEND_PORT", &options.vite_port)
        .arg("gateway")
        .arg("start")
        .arg("--foreground")
        .arg("--port")
        .arg(&options.gateway_port);
    gateway
}

fn dev(options: &DevOptions) -> Result<()> {
    let binary = build_dev(&BuildDevOptions::default())?;
    warn_if_vite_proxy_mismatch(&options.gateway_port)?;

    println!(
        "==> Starting Swage gateway on port {} (debug binary)",
        options.gateway_port
    );
    let mut gateway = dev_gateway_command(&binary, options).spawn()?;

    println!(
        "==> Starting Vite dev server on {}:{}",
        options.vite_host, options.vite_port
    );
    let mut vite = npm_command(FRONTEND_DIR, ["run", "dev", "--"])
        .arg("--host")
        .arg(&options.vite_host)
        .arg("--port")
        .arg(&options.vite_port)
        .arg("--strictPort")
        .spawn()?;

    print_dev_urls(options);
    wait_for_first_exit(&mut gateway, &mut vite)?;
    Ok(())
}

fn fmt() -> Result<()> {
    run_command(
        "Formatting Rust workspace",
        command("cargo", ["fmt", "--all"]),
    )?;
    run_command("Formatting justfile", command("just", ["--fmt"]))?;
    Ok(())
}

fn fmt_check() -> Result<()> {
    run_command(
        "Checking Rust formatting",
        command("cargo", ["fmt", "--all", "--", "--check"]),
    )?;
    run_command(
        "Checking justfile formatting",
        command("just", ["--fmt", "--check"]),
    )?;
    Ok(())
}

fn check() -> Result<()> {
    run_command(
        "Checking Rust workspace",
        command("cargo", ["check", "--workspace", "--all-targets"]),
    )?;
    check_frontend_types()
}

fn check_frontend_types() -> Result<()> {
    setup()?;
    run_command(
        "Checking frontend types",
        npm_command(FRONTEND_DIR, ["run", "check"]),
    )
}

fn clippy() -> Result<()> {
    run_command(
        "Linting Rust workspace",
        command(
            "cargo",
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ),
    )
}

/// The fast, pre-test gate. Keep every static check here so builders have one
/// command that catches branch drift before the full verification gate.
///
/// Clippy over every target is the gate's Rust type check: it compiles all
/// that `cargo check --workspace --all-targets` would and reports the same
/// errors, so the gate does not compile the workspace a second time for it.
fn check_gate() -> Result<()> {
    check_tracked_local_state()?;
    check_tracker_tags()?;
    check_changelog_entries()?;
    check_documentation_indexes()?;
    fmt_check()?;
    check_frontend_types()?;
    check_frontend_design_tokens()?;
    clippy()
}

fn test() -> Result<()> {
    run_with_final_sweep("test", run_test_suite)
}

/// Run the browser journeys against a gateway built from this tree, with the
/// current frontend embedded. Arguments go to Playwright, so one journey runs
/// alone as `just test-e2e -g "<journey title>"`.
///
/// The journeys are not part of `test` or `verify`: they take about as long
/// as the rest of the gate together, so a build run's shakedown runs them once
/// over everything it landed.
fn browser_journeys(args: impl Iterator<Item = String>) -> Result<()> {
    let gateway = build_dev(&BuildDevOptions {
        embed_frontend: true,
    })?;
    // The frontend pins its Playwright version, and with it the Chromium
    // build the journeys drive (both the headless shell Playwright runs and
    // full Chromium, which the gateway's own browser tool uses). Installing it
    // through that pin registers the browser to this checkout, so Playwright
    // keeps it while the pin stands; where it is already present this only
    // checks it.
    run_command(
        "Installing the journeys' Chromium",
        npm_command(FRONTEND_DIR, ["exec", "--", "playwright", "install", "chromium"]),
    )
    .map_err(|error| {
        format!(
            "{error}; the browser journeys need the Chromium the frontend's Playwright pins, which `npm --prefix frontend exec -- playwright install --with-deps chromium` installs"
        )
    })?;
    // Only Cargo knows where its configuration put the executable it built.
    let mut journeys = npm_command(FRONTEND_DIR, ["run", "test:e2e", "--"]);
    journeys
        .args(args)
        .env("SWAGE_E2E_GATEWAY", gateway)
        .env("PLAYWRIGHT_HTML_OPEN", "never");
    run_command("Running browser journeys", journeys)
}

// Both runners need the stand-in binary for Codex's integration tests.
const TEST_FEATURES: &str = "swage-codex/fake-app-server";

/// The gate and repeated measurements must schedule the same workspace.
fn workspace_tests() -> Command {
    command(
        "cargo",
        [
            "nextest",
            "run",
            "--workspace",
            "--features",
            TEST_FEATURES,
            "--profile",
            "ci",
            "--success-output",
            "immediate",
        ],
    )
}

fn run_test_suite() -> Result<()> {
    setup()?;

    let mut failures = Vec::new();
    match env::var("SWAGE_TEST_RUNNER").as_deref() {
        // Nextest's ci profile retries, so a flaky test is reported as a flake
        // instead of failing the run. It cannot run doctests, though — see
        // <https://nexte.st/docs/running/> — so those get their own stage
        // below and are never silently dropped.
        Ok("nextest") => {
            record_stage_result(
                &mut failures,
                "Running Rust tests (nextest)",
                workspace_tests(),
            );
            record_stage_result(
                &mut failures,
                "Running Rust doctests",
                command("cargo", ["test", "--workspace", "--doc"]),
            );
        }
        // Plain `cargo test --workspace` already includes doctests.
        Ok("cargo") | Err(_) => record_stage_result(
            &mut failures,
            "Running Rust tests",
            command(
                "cargo",
                [
                    "test",
                    "--workspace",
                    "--features",
                    TEST_FEATURES,
                    "--no-fail-fast",
                    "--",
                    "--show-output",
                ],
            ),
        ),
        Ok(other) => return Err(format!("unknown SWAGE_TEST_RUNNER '{other}'").into()),
    }
    record_stage_result(
        &mut failures,
        "Running frontend tests",
        npm_command(FRONTEND_DIR, ["test"]),
    );

    // Desktop smoke runs last, but must still run if earlier test stages fail:
    // otherwise a broken desktop shell can hide behind unrelated failures.
    match build_frontend_release_if_needed(false).and_then(|_| install_desktop_deps_if_needed()) {
        Ok(()) => record_stage_result(
            &mut failures,
            "Running desktop smoke test",
            npm_command(DESKTOP_DIR, ["test"]),
        ),
        Err(error) => failures.push(format!("Preparing desktop smoke test failed: {error}")),
    }

    if failures.is_empty() {
        return Ok(());
    }

    Err(format!(
        "test failed in {} stage(s): {}",
        failures.len(),
        failures.join("; ")
    )
    .into())
}

fn record_stage_result(failures: &mut Vec<String>, label: &str, command: Command) {
    if let Err(error) = run_command(label, command) {
        failures.push(error.to_string());
    }
}

fn run_command(label: &str, mut command: Command) -> Result<()> {
    println!("==> {label}");
    let started = Instant::now();
    let status = command.status();
    let elapsed = started.elapsed();
    let succeeded = status.as_ref().is_ok_and(|status| status.success());
    record_stage_timing(label, elapsed, succeeded);
    println!("<== {label}: {}", format_elapsed(elapsed));
    let status = status?;
    if !status.success() {
        return Err(format!("{label} failed with {status}").into());
    }
    Ok(())
}

fn test_lib(mut args: impl Iterator<Item = String>) -> Result<()> {
    let package = args
        .next()
        .ok_or("usage: cargo run -p xtask -- test-lib <package> [filter...]")?;
    let filters: Vec<String> = args.collect();
    let mut command = Command::new("cargo");
    command
        .arg("test")
        .arg("-p")
        .arg(&package)
        .arg("--lib")
        .args(&filters);
    run_command(
        &format!("Running {package} library tests{}", filter_label(&filters)),
        command,
    )
}

fn test_integration(mut args: impl Iterator<Item = String>) -> Result<()> {
    let package = args.next().ok_or(
        "usage: cargo run -p xtask -- test-integration <package> <test-target> [filter...]",
    )?;
    let target = args.next().ok_or(
        "usage: cargo run -p xtask -- test-integration <package> <test-target> [filter...]",
    )?;
    let filters: Vec<String> = args.collect();
    let mut command = Command::new("cargo");
    command
        .arg("test")
        .arg("-p")
        .arg(&package)
        .arg("--test")
        .arg(&target)
        .args(&filters);
    run_command(
        &format!(
            "Running {package} integration test target {target}{}",
            filter_label(&filters)
        ),
        command,
    )
}

fn filter_label(filters: &[String]) -> String {
    if filters.is_empty() {
        String::new()
    } else {
        format!(" matching {}", filters.join(" "))
    }
}

/// The gate: everything that must pass before work lands, run identically here
/// and in CI. `just verify` is the front door; CI runs the same recipe, so the
/// two cannot drift apart.
fn verify() -> Result<()> {
    run_with_final_sweep("verify", || {
        check_gate()?;
        let test_result = run_test_suite();
        let projection_result = check_projections_are_current();
        match (test_result, projection_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(test_error), Err(projection_error)) => Err(format!(
                "test suite failed: {test_error}; projection freshness check failed: {projection_error}"
            )
            .into()),
        }
    })
}

fn check_frontend_design_tokens() -> Result<()> {
    let mut files = Vec::new();
    collect_files(Path::new(FRONTEND_SRC_DIR), &mut files)?;
    files.sort();

    let mut violations = Vec::new();
    for file in files {
        if file.extension().and_then(|extension| extension.to_str()) != Some("svelte") {
            continue;
        }
        let contents = fs::read_to_string(&file)?;
        for (line_number, line, column_offset) in component_style_lines(&contents) {
            for column in off_palette_colour_columns(line) {
                violations.push(format!(
                    "{}:{}:{}",
                    file.display(),
                    line_number,
                    column_offset + column + 1
                ));
            }
        }
    }

    let app_css = Path::new("frontend/src/app.css");
    let app_css_contents = fs::read_to_string(app_css)?;
    for (line_number, line) in app_css_contents.lines().enumerate() {
        for column in off_palette_colour_columns(line) {
            violations.push(format!(
                "{}:{}:{}",
                app_css.display(),
                line_number + 1,
                column + 1
            ));
        }
    }

    if violations.is_empty() {
        println!("==> Component colour tokens are enforced");
        Ok(())
    } else {
        Err(format!(
            "off-palette hexadecimal or rgba() colours found in frontend component styles or app.css:\n  {}\nUse the semantic tokens of frontend/src/lib/styles/tokens.css instead.",
            violations.join("\n  ")
        )
        .into())
    }
}

fn opening_tag_end(line: &str, mut quote: Option<char>) -> (Option<usize>, Option<char>) {
    for (index, character) in line.char_indices() {
        match quote {
            Some(delimiter) if character == delimiter => quote = None,
            Some(_) => {}
            None if matches!(character, '\'' | '\"') => quote = Some(character),
            None if character == '>' => return (Some(index), None),
            None => {}
        }
    }

    (None, quote)
}

fn component_style_lines(contents: &str) -> impl Iterator<Item = (usize, &str, usize)> {
    enum StyleRegion {
        Outside,
        OpeningTag { quote: Option<char> },
        Contents,
    }

    fn is_style_opening_tag(line: &str) -> bool {
        let Some(after_name) = line.strip_prefix("<style") else {
            return false;
        };

        matches!(after_name.chars().next(), None | Some('>'))
            || after_name.chars().next().is_some_and(char::is_whitespace)
    }

    fn style_before_closing_tag(line: &str) -> Option<usize> {
        line.find("</style")
    }

    let mut region = StyleRegion::Outside;
    contents
        .lines()
        .enumerate()
        .filter_map(move |(index, line)| {
            let trimmed = line.trim_start();
            let style_start = match &region {
                StyleRegion::Outside if is_style_opening_tag(trimmed) => {
                    let opening_offset = line.len() - trimmed.len();
                    let (opening_end, quote) = opening_tag_end(&trimmed["<style".len()..], None);
                    match opening_end {
                        Some(end) => Some(opening_offset + "<style".len() + end + 1),
                        None => {
                            region = StyleRegion::OpeningTag { quote };
                            None
                        }
                    }
                }
                StyleRegion::OpeningTag { quote } => {
                    let (opening_end, next_quote) = opening_tag_end(line, *quote);
                    match opening_end {
                        Some(end) => Some(end + 1),
                        None => {
                            region = StyleRegion::OpeningTag { quote: next_quote };
                            None
                        }
                    }
                }
                StyleRegion::Contents => Some(0),
                StyleRegion::Outside => None,
            };

            let style_start = style_start?;
            let style = &line[style_start..];
            if let Some(closing) = style_before_closing_tag(style) {
                region = StyleRegion::Outside;
                return (!style[..closing].is_empty()).then_some((
                    index + 1,
                    &style[..closing],
                    style_start,
                ));
            }

            region = StyleRegion::Contents;
            (!style.is_empty()).then_some((index + 1, style, style_start))
        })
}

fn off_palette_colour_columns(line: &str) -> Vec<usize> {
    let mut columns = hexadecimal_colour_columns(line);
    columns.extend(rgba_colour_columns(line));
    columns.sort_unstable();
    columns
}

fn hexadecimal_colour_columns(line: &str) -> Vec<usize> {
    let bytes = line.as_bytes();
    let mut columns = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'#' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
            end += 1;
        }
        if matches!(end - start, 3 | 4 | 6 | 8) {
            columns.push(index);
        }
        index = end.max(index + 1);
    }
    columns
}

fn rgba_colour_columns(line: &str) -> Vec<usize> {
    line.char_indices()
        .filter_map(|(column, _)| {
            let function = line.get(column..column + "rgba(".len())?;
            if !function.eq_ignore_ascii_case("rgba(") {
                return None;
            }
            let remainder = &line[column + function.len()..];
            let closing = remainder.find(')')?;
            let arguments = &remainder[..closing];
            rgba_arguments_are_valid(arguments).then_some(column)
        })
        .collect()
}

fn rgba_arguments_are_valid(arguments: &str) -> bool {
    if arguments.contains(',') {
        let values = arguments.split(',').map(str::trim).collect::<Vec<_>>();
        return matches!(values.len(), 3 | 4) && values.iter().all(|value| !value.is_empty());
    }

    let (colour, alpha) = match arguments.split_once('/') {
        Some((colour, alpha)) if !alpha.contains('/') => (colour, Some(alpha.trim())),
        Some(_) => return false,
        None => (arguments, None),
    };
    colour.split_whitespace().count() == 3 && alpha.is_none_or(|value| !value.is_empty())
}

/// Local runtime state must not be tracked. Cheap, and it catches a class of
/// accident that is tedious to unpick once it reaches history.
fn check_tracked_local_state() -> Result<()> {
    run_command(
        "Checking for tracked local state",
        command("scripts/check-tracked-local-state.sh", []),
    )?;
    check_configured_estate_leakage()
}

/// The indexes generated from the documentation pages (`llms-full.txt` and
/// the index regions inside the pages) must match their pages. Needs no test
/// run, so it belongs with the static checks.
fn check_documentation_indexes() -> Result<()> {
    run_command(
        "Checking documentation indexes are current",
        command(
            "bash",
            [
                "shipped/skills/project-docs/scripts/doc-indexes.sh",
                "--check",
            ],
        ),
    )
}

/// Where swage-protocol's projection test writes the contract it projects.
const PROJECTION_DIRECTORIES: [&str; 2] =
    ["crates/swage-protocol/schema", "frontend/src/lib/protocol"];

/// swage-protocol's projection test *rewrites* the committed JSON Schema and
/// TypeScript contract as it runs. Passing tests therefore prove the contract
/// regenerates, not that what was committed matches — a dirty tree here means
/// the projections in the commit were stale, and a projection file git does
/// not track means a type the commit projects was never committed. Runs last,
/// once the tests that regenerate them are done.
fn check_projections_are_current() -> Result<()> {
    run_command("Checking protocol projections are current", {
        let mut diff = command("git", ["diff", "--exit-code", "--"]);
        diff.args(PROJECTION_DIRECTORIES);
        diff
    })?;
    let untracked = Command::new("git")
        .args(["ls-files", "--others", "--exclude-standard", "--"])
        .args(PROJECTION_DIRECTORIES)
        .output()?;
    if !untracked.status.success() {
        return Err(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&untracked.stderr)
        )
        .into());
    }
    let untracked = String::from_utf8_lossy(&untracked.stdout);
    if !untracked.trim().is_empty() {
        return Err(format!(
            "generated protocol projections are not committed:\n{}",
            untracked.trim_end()
        )
        .into());
    }
    Ok(())
}

fn run_sweep() -> Result<()> {
    let before = ArtifactBudgetSnapshot::capture()?;
    let result = cargo_sweep();
    let after = ArtifactBudgetSnapshot::capture()?;
    print_artifact_budget_summary("sweep", &before, &after);
    result
}

fn release(options: &ReleaseOptions) -> Result<PathBuf> {
    setup()?;
    build_frontend_release_if_needed(options.force_frontend)?;
    build_gateway(Profile::Release)
}

fn install(options: &InstallOptions) -> Result<()> {
    let binary = if options.skip_frontend {
        ensure_file(
            FRONTEND_DIST_INDEX,
            "frontend/dist is missing; re-run without --skip-frontend",
        )?;
        println!("==> Reusing existing frontend/dist");
        build_gateway(Profile::Release)?
    } else {
        release(&ReleaseOptions::default())?
    };

    fs::create_dir_all(&options.prefix)?;
    let installed_binary = options.prefix.join(BINARY_NAME);
    publish_binary_atomically(&binary, &installed_binary)?;
    println!("==> Installed swage to {}", installed_binary.display());

    let options = if options.lan_mode {
        let path = swage_config::discovery::effective_root_path().join("service.json");
        let options = options.with_missing_lan_defaults(&path)?;
        run_command(
            "Saving gateway binding defaults",
            lan_configuration_command(&installed_binary, &options),
        )?;
        options
    } else {
        options.clone()
    };

    let gateway_restarted = hot_swap_gateway_if_running(&installed_binary)?;
    write_install_next_steps(&mut io::stdout(), &options, gateway_restarted)?;
    Ok(())
}

fn publish_binary_atomically(source: &Path, installed_binary: &Path) -> Result<()> {
    let temp_binary = temporary_install_path(installed_binary)?;

    fs::copy(source, &temp_binary)?;
    make_executable(&temp_binary)?;

    // Replacing the path keeps a running old executable mapped while new
    // starts resolve to the freshly installed binary. A direct overwrite can
    // fail with ETXTBSY when the installed binary is the live gateway process.
    fs::rename(&temp_binary, installed_binary).inspect_err(|_error| {
        let _ = fs::remove_file(&temp_binary);
    })?;
    Ok(())
}

fn temporary_install_path(installed_binary: &Path) -> Result<PathBuf> {
    let file_name = installed_binary
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "installed binary path has no valid file name: {}",
                installed_binary.display()
            )
        })?;
    Ok(installed_binary.with_file_name(format!(".{file_name}.installing.{}", std::process::id())))
}

fn lan_configuration_command(binary: &Path, options: &InstallOptions) -> Command {
    let mut command = Command::new(binary);
    command.args(["gateway", "set-defaults"]);
    if let Some(host) = &options.host {
        command.args(["--host", host]);
    }
    if let Some(port) = options.port {
        command.args(["--port", &port.to_string()]);
    }
    command
}

fn hot_swap_gateway_if_running(installed_binary: &Path) -> Result<bool> {
    let status = Command::new(installed_binary)
        .args(["gateway", "status"])
        .stderr(Stdio::null())
        .output()?;

    // Status also succeeds when no gateway exists. Its healthy-running line
    // is emitted only after the process and live health check both succeed.
    if !status.status.success()
        || !String::from_utf8_lossy(&status.stdout)
            .lines()
            .any(|line| line.starts_with("Gateway is running (PID "))
    {
        return Ok(false);
    }

    run_command("Hot-swapping running gateway", {
        let mut command = Command::new(installed_binary);
        command.args(["gateway", "restart"]);
        command
    })?;
    Ok(true)
}

fn install_frontend_deps_if_needed() -> Result<()> {
    let current_hash = deps_hash(FRONTEND_DIR)?;
    let previous_hash = read_stamp(FRONTEND_DEPS_STAMP)?;
    if !Path::new("frontend/node_modules").is_dir()
        || previous_hash.as_deref() != Some(&current_hash)
    {
        run_command(
            "Installing frontend dependencies",
            npm_command(FRONTEND_DIR, ["ci"]),
        )?;
        write_stamp(FRONTEND_DEPS_STAMP, &current_hash)?;
    } else {
        println!("==> Frontend dependencies already installed");
    }
    Ok(())
}

fn install_desktop_deps_if_needed() -> Result<()> {
    let current_hash = deps_hash(DESKTOP_DIR)?;
    let previous_hash = read_stamp(DESKTOP_DEPS_STAMP)?;
    if !Path::new("desktop/node_modules").is_dir()
        || previous_hash.as_deref() != Some(&current_hash)
    {
        run_command(
            "Installing desktop dependencies",
            npm_command(DESKTOP_DIR, ["ci"]),
        )?;
        write_stamp(DESKTOP_DEPS_STAMP, &current_hash)?;
    } else {
        println!("==> Desktop dependencies already installed");
    }
    Ok(())
}

fn build_frontend_release_if_needed(force: bool) -> Result<()> {
    let current_hash = frontend_release_hash()?;
    let previous_hash = read_stamp(FRONTEND_RELEASE_STAMP)?;
    if force
        || previous_hash.as_deref() != Some(&current_hash)
        || !Path::new(FRONTEND_DIST_INDEX).is_file()
    {
        run_command(
            "Building frontend release bundle",
            npm_command(FRONTEND_DIR, ["run", "build"]),
        )?;
        ensure_file(
            FRONTEND_DIST_INDEX,
            "frontend release build did not produce frontend/dist/index.html",
        )?;
        write_stamp(FRONTEND_RELEASE_STAMP, &current_hash)?;
    } else {
        println!("==> Frontend release bundle unchanged");
    }
    Ok(())
}

fn deps_hash(package_dir: &str) -> Result<String> {
    let mut hasher = Sha256::new();
    hash_command_output(&mut hasher, "node", ["--version"])?;
    hash_command_output(&mut hasher, "npm", ["--version"])?;
    hash_file_if_present(
        &mut hasher,
        Path::new(package_dir).join("package.json").as_path(),
    )?;
    hash_file_if_present(
        &mut hasher,
        Path::new(package_dir).join("package-lock.json").as_path(),
    )?;
    hash_file_if_present(
        &mut hasher,
        Path::new(package_dir).join("npm-shrinkwrap.json").as_path(),
    )?;
    Ok(hex_digest(hasher))
}

fn frontend_release_hash() -> Result<String> {
    let mut hasher = Sha256::new();
    hash_command_output(&mut hasher, "node", ["--version"])?;
    hash_command_output(&mut hasher, "npm", ["--version"])?;

    for path in [
        "frontend/index.html",
        "frontend/package.json",
        "frontend/package-lock.json",
        "frontend/npm-shrinkwrap.json",
        "frontend/svelte.config.js",
        "frontend/tsconfig.json",
        "frontend/vite.config.ts",
    ] {
        hash_file_if_present(&mut hasher, Path::new(path))?;
    }

    hash_dir_if_present(&mut hasher, Path::new("frontend/public"))?;
    hash_dir(&mut hasher, Path::new("frontend/src"))?;
    Ok(hex_digest(hasher))
}

fn hash_command_output<const N: usize>(
    hasher: &mut Sha256,
    program: &str,
    args: [&str; N],
) -> Result<()> {
    let output = Command::new(program).args(args).output()?;
    if !output.status.success() {
        return Err(format!("{program} command failed while hashing inputs").into());
    }
    hasher.update(program.as_bytes());
    hasher.update(&output.stdout);
    Ok(())
}

fn hash_file_if_present(hasher: &mut Sha256, path: &Path) -> Result<()> {
    if path.is_file() {
        hash_file(hasher, path)?;
    } else {
        hasher.update(format!("missing:{}", stable_missing_label(path)).as_bytes());
    }
    Ok(())
}

fn hash_dir_if_present(hasher: &mut Sha256, path: &Path) -> Result<()> {
    if path.is_dir() {
        hash_dir(hasher, path)?;
    } else {
        hasher.update(format!("missing-dir:{}", stable_missing_label(path)).as_bytes());
    }
    Ok(())
}

fn hash_dir(hasher: &mut Sha256, path: &Path) -> Result<()> {
    let mut files = Vec::new();
    collect_files(path, &mut files)?;
    files.sort();
    for file in files {
        hash_file(hasher, &file)?;
    }
    Ok(())
}

fn collect_files(path: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if !matches!(name, ".git" | "target" | "node_modules" | "dist") {
                collect_files(&path, files)?;
            }
        } else if path.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

fn hash_file(hasher: &mut Sha256, path: &Path) -> Result<()> {
    let stable_path = fs::canonicalize(path)?;
    hasher.update(stable_path.to_string_lossy().as_bytes());
    hasher.update(fs::read(path)?);
    Ok(())
}

fn stable_missing_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().to_string(),
    )
}

fn hex_digest(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        })
}

fn read_stamp(path: &str) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(value) => Ok(Some(value.trim().to_string())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_stamp(path: &str, value: &str) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{value}\n"))?;
    Ok(())
}

fn require_command(program: &str) -> Result<()> {
    let status = Command::new(program)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(format!("required command not found: {program}").into())
        }
        Err(error) => Err(error.into()),
    }
}

fn command<const N: usize>(program: &str, args: [&str; N]) -> Command {
    let mut command = Command::new(program);
    command.args(args);
    command
}

fn npm_command<const N: usize>(package_dir: &str, args: [&str; N]) -> Command {
    let mut command = Command::new("npm");
    command.arg("--prefix").arg(package_dir).args(args);
    command
}

fn cargo_sweep() -> Result<()> {
    if Command::new("cargo-sweep")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        println!("==> Skipping cargo sweep (install with: cargo install cargo-sweep)");
        return Ok(());
    }

    run_command(
        "Capping target/ at 50 GB",
        command("cargo", ["sweep", "--maxsize", TARGET_MAX_SIZE_MB_ARG]),
    )?;
    prune_debug_incremental_if_needed(&resolved_cargo_target_paths()?)
}

fn prune_debug_incremental_if_needed(paths: &CargoTargetPaths) -> Result<()> {
    if allocated_disk_usage(&paths.root)? <= TARGET_MAX_SIZE_BYTES {
        return Ok(());
    }

    let incremental_dir = &paths.debug_incremental;
    if !incremental_dir.is_dir() {
        return Ok(());
    }

    println!(
        "==> Removing {} because {} is still above 50 GB after cargo sweep",
        incremental_dir.display(),
        paths.root.display(),
    );
    fs::remove_dir_all(incremental_dir)?;
    Ok(())
}

#[derive(Debug, Clone)]
struct ArtifactBudgetSnapshot {
    target: u64,
    debug_deps: u64,
    debug_incremental: u64,
}

impl ArtifactBudgetSnapshot {
    fn capture() -> io::Result<Self> {
        let paths =
            resolved_cargo_target_paths().map_err(|error| io::Error::other(error.to_string()))?;
        Ok(Self {
            target: allocated_disk_usage(&paths.root)?,
            debug_deps: allocated_disk_usage(&paths.debug_deps)?,
            debug_incremental: allocated_disk_usage(&paths.debug_incremental)?,
        })
    }
}

fn print_artifact_budget_summary(
    label: &str,
    before: &ArtifactBudgetSnapshot,
    after: &ArtifactBudgetSnapshot,
) {
    let cleaned = before.target.saturating_sub(after.target);
    let growth = after.target.saturating_sub(before.target);

    println!("==> Build artifact budget after {label}");
    println!(
        "    target/debug/deps:        {}",
        format_bytes(after.debug_deps)
    );
    println!(
        "    target/debug/incremental: {}",
        format_bytes(after.debug_incremental)
    );
    println!(
        "    target total:             {}",
        format_bytes(after.target)
    );
    if cleaned > 0 {
        println!("    cleaned:                  {}", format_bytes(cleaned));
    } else if growth > 0 {
        println!(
            "    cleaned:                  0 B (grew by {})",
            format_bytes(growth)
        );
    } else {
        println!("    cleaned:                  0 B");
    }
}

fn allocated_disk_usage(path: &Path) -> io::Result<u64> {
    if !path.exists() {
        return Ok(0);
    }

    let metadata = fs::symlink_metadata(path)?;
    let mut size = allocated_size(&metadata);
    if !metadata.file_type().is_dir() {
        return Ok(size);
    }

    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        size += allocated_disk_usage(&path)?;
    }
    Ok(size)
}

fn run_with_final_sweep(label: &str, action: impl FnOnce() -> Result<()>) -> Result<()> {
    let before = ArtifactBudgetSnapshot::capture()?;
    let action_result = action();

    // Rust test links can leave large temporary artefacts even when the command
    // fails, so the cleanup is intentionally a final step rather than a success
    // path afterthought.
    let sweep_result = cargo_sweep();
    let after = ArtifactBudgetSnapshot::capture()?;
    print_artifact_budget_summary(label, &before, &after);

    match (action_result, sweep_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(action_error), Err(sweep_error)) => Err(format!(
            "{label} failed: {action_error}; final cargo sweep also failed: {sweep_error}"
        )
        .into()),
    }
}

#[cfg(unix)]
fn allocated_size(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.blocks() * 512
}

#[cfg(not(unix))]
fn allocated_size(metadata: &fs::Metadata) -> u64 {
    metadata.len()
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn ensure_file(path: impl AsRef<Path>, message: &str) -> Result<()> {
    if path.as_ref().is_file() {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn wait_for_first_exit(gateway: &mut Child, vite: &mut Child) -> Result<()> {
    loop {
        if let Some(status) = gateway.try_wait()? {
            let _ = vite.kill();
            let _ = vite.wait();
            return if status.success() {
                Ok(())
            } else {
                Err(format!("Swage gateway exited with {status}").into())
            };
        }

        if let Some(status) = vite.try_wait()? {
            let _ = gateway.kill();
            let _ = gateway.wait();
            return if status.success() {
                Ok(())
            } else {
                Err(format!("Vite dev server exited with {status}").into())
            };
        }

        thread::sleep(Duration::from_millis(250));
    }
}

fn print_dev_urls(options: &DevOptions) {
    println!();
    println!(
        "    Gateway API:       http://127.0.0.1:{}",
        options.gateway_port
    );
    println!(
        "    Web UI:            http://localhost:{}",
        options.vite_port
    );
    println!("    Gateway UI route:  redirects to the live Vite UI");
    println!(
        "    LAN UI:            http://{}:{}",
        lan_ip().unwrap_or_else(|| "<this-machine-ip>".to_string()),
        options.vite_port
    );
    println!();
    println!("    LAN exposure warning: the dev server has no authentication.");
    println!("    Only run this on networks you trust.");
    println!("    Ctrl-C to stop both.");
    println!();
}

fn write_install_next_steps(
    output: &mut impl io::Write,
    options: &InstallOptions,
    gateway_restarted: bool,
) -> io::Result<()> {
    let prefix = &options.prefix;
    writeln!(output)?;
    writeln!(output, "Next steps:")?;
    if !path_contains(prefix) {
        writeln!(output, "  {} is not on PATH yet.", prefix.display())?;
        writeln!(
            output,
            "     fish: set -U fish_user_paths \"{}\" $fish_user_paths",
            prefix.display()
        )?;
        writeln!(
            output,
            "     bash: echo 'export PATH=\"{}:$PATH\"' >> ~/.bashrc",
            prefix.display()
        )?;
        writeln!(output, "     Open a new shell after updating PATH.")?;
    }
    if !gateway_restarted {
        writeln!(output, "  Start the gateway with swage gateway start.")?;
    }

    if gateway_restarted {
        writeln!(
            output,
            "  The gateway is running. Find its browser address with swage gateway status."
        )?;
    } else if options.lan_mode {
        if let (Some(host), Some(port)) = (options.host.as_deref(), options.port)
            && port != 0
        {
            let bare_host = host.trim_start_matches('[').trim_end_matches(']');
            let local_host = match bare_host.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V4(ip)) if ip.is_unspecified() => "127.0.0.1",
                Ok(std::net::IpAddr::V6(ip)) if ip.is_unspecified() => "::1",
                _ => bare_host,
            };
            let url_host = if local_host.contains(':') {
                format!("[{local_host}]")
            } else {
                local_host.to_owned()
            };
            writeln!(output, "  Open http://{url_host}:{port} in a browser.")?;
        } else {
            writeln!(
                output,
                "  Find the browser address after startup with swage gateway status."
            )?;
        }
    } else {
        writeln!(
            output,
            "  Open the address printed at startup in a browser."
        )?;
    }

    if options.lan_mode {
        writeln!(
            output,
            "  Use network bindings only on trusted private networks."
        )?;
        writeln!(
            output,
            "  For a wildcard binding, use this machine's LAN IP address and the gateway's port from another device."
        )?;
        writeln!(
            output,
            "  If the UI asks you to pair, run swage gateway pair on this machine."
        )?;
    }
    Ok(())
}

fn warn_if_vite_proxy_mismatch(gateway_port: &str) -> Result<()> {
    let config = fs::read_to_string("frontend/vite.config.ts")?;
    let Some(proxy_marker) = config.split("http://127.0.0.1:").nth(1) else {
        return Ok(());
    };
    let expected_port = proxy_marker
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    if !expected_port.is_empty() && expected_port != gateway_port {
        eprintln!(
            "==> Note: vite.config.ts proxies /api to port {expected_port}, but the gateway will run on {gateway_port}."
        );
    }
    Ok(())
}

fn lan_ip() -> Option<String> {
    let hostname_output = Command::new("hostname").arg("-I").output().ok()?;
    if hostname_output.status.success() {
        let output = String::from_utf8_lossy(&hostname_output.stdout);
        if let Some(ip) = output.split_whitespace().next() {
            return Some(ip.to_string());
        }
    }
    None
}

fn path_contains(prefix: &Path) -> bool {
    env::var_os("PATH").is_some_and(|paths| env::split_paths(&paths).any(|path| path == prefix))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn home_dir() -> Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".into())
}

fn option_value(arg: &str) -> &str {
    arg.split_once('=').map_or("", |(_, value)| value)
}

fn print_help() {
    println!(
        "Usage: cargo run -p xtask -- <command>\n\nCommands:\n  setup\n  build-dev [--embed-frontend]\n  dev [--gateway-port PORT] [--vite-host HOST] [--vite-port PORT]\n  fmt\n  fmt-check\n  check (workspace and frontend type check only)\n  check-gate (full static rung)\n  check-tracker-tags\n  check-changelog-entries\n  gather-changelog (moves changelog.d/ entries into CHANGELOG.md)\n  check-estate-leakage (requires SWAGE_ESTATE_DENYLIST)\n  check-design-tokens\n  clippy\n  test\n  test-e2e [playwright arguments...] (browser journeys)\n  test-repeat <filter> <count>\n  test-lib <package> [filter...]\n  test-integration <package> <test-target> [filter...]\n  verify (alias: ci)\n  check-release [--quick | --hosted] [commit] (by default, what is staged)\n  assert-release-checked <tag or commit>\n  check-upgrade [release tag]\n  record-release-data-root <version>\n  sweep\n  release [--force-frontend]\n  install [--prefix DIR] [--skip-frontend] [--lan] [--host HOST] [--port PORT]"
    );
}

#[cfg(test)]
mod tests {
    use super::{InstallOptions, built_executable, lan_configuration_command};
    use std::path::Path;
    use std::path::PathBuf;

    use super::{
        DevOptions, cargo_target_paths, component_style_lines, dev_gateway_command,
        off_palette_colour_columns,
    };

    // The mapping translates reader-facing names, not the gate's stage order.
    // Unknown calls fail rather than disappearing from the comparison.
    fn gate_stage_name(call: &str) -> &str {
        match call {
            "check_tracked_local_state" => "Tracked-local-state check",
            "check_tracker_tags" => "Tracker-tag check",
            "check_changelog_entries" => "Changelog-entry check",
            "check_documentation_indexes" => "Documentation-index check",
            "fmt_check" => "Format check",
            "check_frontend_types" => "Frontend type check",
            "check_frontend_design_tokens" => "Frontend design-token check",
            "clippy" => "Clippy",
            "check_gate" => "Static gate",
            "run_test_suite" => "Test suite",
            "check_projections_are_current" => "Projection freshness",
            other => panic!("cannot identify documented gate stage for xtask call {other}"),
        }
    }

    fn gate_function_body<'a>(source: &'a str, name: &str) -> &'a str {
        source
            .split_once(&format!("fn {name}() -> Result<()> {{\n"))
            .unwrap_or_else(|| panic!("cannot find xtask gate function {name}"))
            .1
            .split_once("\n}")
            .unwrap_or_else(|| panic!("cannot find closing brace for xtask gate function {name}"))
            .0
    }

    /// The stages `AGENTS.md` lists under a recipe's bullet: the bold name that
    /// opens each numbered item, up to the next bullet or unindented line.
    fn documented_stages<'a>(guidance: &'a str, recipe: &str) -> Vec<&'a str> {
        let opening = format!("\n- `just {recipe}` ");
        let stages: Vec<_> = guidance
            .split_once(&opening)
            .unwrap_or_else(|| panic!("cannot find the `just {recipe}` bullet in AGENTS.md"))
            .1
            .lines()
            .skip(1)
            .take_while(|line| line.is_empty() || line.starts_with(' '))
            .filter_map(|line| {
                let (number, rest) = line.trim_start().split_once(". ")?;
                let number = number.parse::<usize>().ok()?;
                let name = rest
                    .strip_prefix("**")
                    .and_then(|rest| rest.split_once("**"))
                    .unwrap_or_else(|| panic!("gate stage lacks a bold name: {line}"))
                    .0;
                Some((number, name))
            })
            .collect();
        for (index, (number, name)) in stages.iter().enumerate() {
            assert_eq!(
                *number,
                index + 1,
                "`just {recipe}` stage {name} is misnumbered in AGENTS.md"
            );
        }
        stages.into_iter().map(|(_, name)| name).collect()
    }

    #[test]
    fn explicit_binding_requires_lan() {
        for args in [["--host", "127.0.0.1"], ["--port", "3000"]] {
            let result = InstallOptions::parse(args.into_iter().map(str::to_owned));
            assert!(
                result.is_err(),
                "explicit {args:?} was silently accepted without --lan"
            );
            assert!(result.err().unwrap().to_string().contains("--lan"));
        }
        assert!(InstallOptions::parse(std::iter::empty()).is_ok());
    }

    fn lan_next_steps(host: Option<&str>, port: Option<u16>) -> String {
        let mut output = Vec::new();
        super::write_install_next_steps(
            &mut output,
            &InstallOptions {
                prefix: PathBuf::from("/isolated/bin"),
                lan_mode: true,
                host: host.map(str::to_owned),
                port,
                skip_frontend: false,
            },
            false,
        )
        .unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn next_steps_bracket_ipv6_once() {
        for (host, expected) in [
            ("::1", "http://[::1]:4321"),
            ("[::1]", "http://[::1]:4321"),
            ("192.0.2.10", "http://192.0.2.10:4321"),
            ("gateway.example", "http://gateway.example:4321"),
        ] {
            let output = lan_next_steps(Some(host), Some(4321));
            let urls: Vec<_> = output
                .split_whitespace()
                .filter(|word| word.contains("://"))
                .collect();
            assert_eq!(urls, [expected], "{output}");
        }
    }

    #[test]
    fn next_steps_find_ephemeral_port_through_status() {
        let output = lan_next_steps(Some("[::1]"), Some(0));
        assert!(
            !output.contains("http://"),
            "ephemeral port is not a usable URL: {output}"
        );
        assert!(output.contains("swage gateway status"), "{output}");
    }

    #[cfg(unix)]
    fn assert_hot_swap(status_output: &str, status_code: u8, expected_restart: bool) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::var_os("SWAGE_TEST_SCRATCH_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "install-fake-{}-{status_code}-{expected_restart}",
                std::process::id()
            ));
        std::fs::create_dir(&root).unwrap();
        let binary = root.join("swage");
        let calls = root.join("calls");
        // Only this fake can be executed; it records whether restart was requested.
        // The script is written beside it and copied into place by `cp`, so no
        // file descriptor open for writing the executable ever exists in this
        // process: a test thread forking meanwhile would inherit one, and
        // running the fake would then fail as a busy text file.
        let script = root.join("swage.sh");
        std::fs::write(&script, format!(
            "#!/bin/sh\ncase \"$*\" in\n'gateway status') printf '%s\\n' '{status_output}'; exit {status_code};;\n'gateway restart') printf restart > \"${{0%/*}}/calls\";;\n*) exit 99;;\nesac\n"
        )).unwrap();
        let copied = std::process::Command::new("cp")
            .arg(&script)
            .arg(&binary)
            .status()
            .unwrap();
        assert!(copied.success(), "the fake could not be put in place");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let result = super::hot_swap_gateway_if_running(&binary);
        let restarted = calls.exists();
        std::fs::remove_dir_all(&root).unwrap();
        let gateway_restarted = result.unwrap();
        assert_eq!(gateway_restarted, expected_restart);
        assert_eq!(
            restarted, expected_restart,
            "status {status_output:?} with exit {status_code}"
        );
        for lan_mode in [false, true] {
            let options = InstallOptions {
                prefix: root.clone(),
                lan_mode,
                host: Some("0.0.0.0".into()),
                port: Some(4321),
                skip_frontend: true,
            };
            let mut output = Vec::new();
            super::write_install_next_steps(&mut output, &options, gateway_restarted).unwrap();
            let output = String::from_utf8(output).unwrap();
            assert_eq!(
                output.contains("swage gateway start"),
                !restarted,
                "{output}"
            );
            if restarted {
                assert!(output.contains("swage gateway status"), "{output}");
                assert!(!output.contains("http://127.0.0.1:4321"), "{output}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn absent_gateway_stays_stopped() {
        assert_hot_swap("Gateway is not running", 0, false);
    }

    #[cfg(unix)]
    #[test]
    fn failed_status_cannot_trigger_restart() {
        assert_hot_swap("Gateway is running (PID 123)", 1, false);
    }

    #[cfg(unix)]
    #[test]
    fn proven_running_gateway_is_restarted() {
        assert_hot_swap(
            "Gateway is running (PID 123)\n  Address: http://127.0.0.1:4321",
            0,
            true,
        );
    }

    #[test]
    fn lan_install_saves_the_requested_binding_with_a_valid_command() {
        let parsed = InstallOptions::parse(
            ["--lan", "--host", "192.0.2.10", "--port", "4321"]
                .into_iter()
                .map(str::to_owned),
        );
        assert!(parsed.is_ok(), "caller-supplied binding was refused");
        let options = parsed.unwrap();
        let command = lan_configuration_command(Path::new("/isolated/swage"), &options);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "gateway",
                "set-defaults",
                "--host",
                "192.0.2.10",
                "--port",
                "4321"
            ]
        );
    }

    fn lan_args_with_saved_defaults(flags: &[&str], saved: Option<&str>) -> Vec<String> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT_ROOT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::var_os("SWAGE_TEST_SCRATCH_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "install-binding-{}-{}",
                std::process::id(),
                NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
            ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("service.json");
        if let Some(saved) = saved {
            std::fs::write(&path, saved).unwrap();
        }
        let parsed = InstallOptions::parse(flags.iter().map(|flag| (*flag).to_owned())).unwrap();
        let options = parsed.with_missing_lan_defaults(&path).unwrap();
        let command = lan_configuration_command(Path::new("/isolated/swage"), &options);
        let args = command
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect();
        std::fs::remove_dir_all(&root).unwrap();
        args
    }

    #[test]
    fn lan_defaults_preserve_unspecified_saved_bindings() {
        let saved = r#"{"host":"[::1]","port":6789,"config":"chosen-topic"}"#;
        for (flags, expected) in [
            (
                vec!["--lan", "--port", "4321"],
                vec!["gateway", "set-defaults", "--port", "4321"],
            ),
            (
                vec!["--lan", "--host", "192.0.2.10"],
                vec!["gateway", "set-defaults", "--host", "192.0.2.10"],
            ),
            (vec!["--lan"], vec!["gateway", "set-defaults"]),
            (
                vec!["--lan", "--host", "0.0.0.0", "--port", "3000"],
                vec![
                    "gateway",
                    "set-defaults",
                    "--host",
                    "0.0.0.0",
                    "--port",
                    "3000",
                ],
            ),
        ] {
            assert_eq!(
                lan_args_with_saved_defaults(&flags, Some(saved)),
                expected,
                "{flags:?}"
            );
        }
        assert_eq!(
            lan_args_with_saved_defaults(&["--lan"], Some(r#"{"host":"[::1]","port":0}"#)),
            ["gateway", "set-defaults"]
        );
        for saved in [
            None,
            Some(r#"{"host":null,"port":null,"config":"chosen-topic"}"#),
        ] {
            assert_eq!(
                lan_args_with_saved_defaults(&["--lan"], saved),
                [
                    "gateway",
                    "set-defaults",
                    "--host",
                    "0.0.0.0",
                    "--port",
                    "3000"
                ]
            );
        }
    }

    #[test]
    fn next_steps_for_unspecified_bindings_use_status() {
        for (host, port) in [(None, Some(4321)), (Some("127.0.0.1"), None), (None, None)] {
            let output = lan_next_steps(host, port);
            assert!(
                !output.contains("://"),
                "unspecified saved binding was guessed: {output}"
            );
            assert!(output.contains("swage gateway status"), "{output}");
        }
    }

    #[test]
    fn documented_verification_gate_matches_executed_stages() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let source = std::fs::read_to_string(root.join("xtask/src/main.rs"))
            .expect("cannot read xtask/src/main.rs gate source");
        let guidance =
            std::fs::read_to_string(root.join("AGENTS.md")).expect("cannot read AGENTS.md");

        let mut static_stages = Vec::new();
        for line in gate_function_body(&source, "check_gate").lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") || line == "Ok(())" {
                continue;
            }
            let call = line
                .strip_suffix("()?;")
                .or_else(|| line.strip_suffix("()"))
                .unwrap_or_else(|| panic!("unrecognised gate source line in check_gate: {line}"));
            static_stages.push(gate_stage_name(call));
        }
        assert!(
            !static_stages.is_empty(),
            "cannot find any executed gate stages in xtask function check_gate"
        );
        assert_eq!(
            documented_stages(&guidance, "check-gate"),
            static_stages,
            "check-gate stages in AGENTS.md differ from xtask execution order"
        );

        let mut verify_stages = Vec::new();
        // Only the current result-collection wrapper is non-stage scaffolding.
        // Keep exact lines: a new call inside a match arm or wrapper must fail.
        let verify_scaffolding = [
            "run_with_final_sweep(\"verify\", || {",
            "match (test_result, projection_result) {",
            "(Ok(()), Ok(())) => Ok(()),",
            "(Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),",
            "(Err(test_error), Err(projection_error)) => Err(format!(",
            "\"test suite failed: {test_error}; projection freshness check failed: {projection_error}\"",
            ")",
            ".into()),",
            "}",
            "})",
        ];
        for line in gate_function_body(&source, "verify").lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            if let Some(call) = line.strip_suffix("()?;") {
                verify_stages.push(gate_stage_name(call));
            } else if let Some(call) = line
                .strip_prefix("let ")
                .and_then(|line| line.split_once(" = "))
                .and_then(|(_, value)| value.strip_suffix("();"))
            {
                // These calls retain both results so neither final stage is skipped.
                verify_stages.push(gate_stage_name(call));
            } else {
                assert!(
                    verify_scaffolding.contains(&line),
                    "unrecognised gate source line in verify: {line}"
                );
            }
        }
        assert_eq!(
            documented_stages(&guidance, "verify"),
            verify_stages,
            "verify stages in AGENTS.md differ from xtask execution order"
        );
    }

    #[test]
    fn derives_all_xtask_artifact_paths_from_the_resolved_cargo_target_directory() {
        let paths = cargo_target_paths(PathBuf::from("/custom/cargo-target"));

        assert_eq!(paths.root, PathBuf::from("/custom/cargo-target"));
        assert_eq!(
            paths.debug_deps,
            PathBuf::from("/custom/cargo-target/debug/deps")
        );
        assert_eq!(
            paths.debug_incremental,
            PathBuf::from("/custom/cargo-target/debug/incremental")
        );
    }

    #[test]
    fn the_built_executable_is_the_one_cargo_reports() {
        let messages = r#"{"reason":"compiler-artifact","target":{"name":"swage_gateway"},"executable":null}
{"reason":"compiler-artifact","target":{"name":"swage"},"executable":"/t/x86_64-unknown-linux-gnu/debug/swage"}
{"reason":"build-finished","success":true}"#;
        assert_eq!(
            built_executable(messages.as_bytes()).unwrap(),
            PathBuf::from("/t/x86_64-unknown-linux-gnu/debug/swage")
        );
        assert!(
            built_executable(r#"{"reason":"build-finished","success":true}"#.as_bytes()).is_err()
        );
    }

    #[test]
    fn dev_gateway_command_starts_the_built_executable() {
        let binary = Path::new("/custom/cargo-target/x86_64-unknown-linux-gnu/debug/swage");
        let options = DevOptions {
            gateway_port: "32143".to_owned(),
            vite_host: "127.0.0.1".to_owned(),
            vite_port: "5173".to_owned(),
        };

        let command = dev_gateway_command(binary, &options);

        assert_eq!(command.get_program(), binary);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["gateway", "start", "--foreground", "--port", "32143"],
        );
    }

    fn component_colour_columns(contents: &str) -> Vec<(usize, usize)> {
        component_style_lines(contents)
            .flat_map(|(line_number, line, column_offset)| {
                off_palette_colour_columns(line)
                    .into_iter()
                    .map(move |column| (line_number, column_offset + column + 1))
            })
            .collect()
    }

    #[test]
    fn scans_a_style_tag_on_its_own_line_without_scanning_surrounding_markup() {
        assert_eq!(
            component_colour_columns(
                "<aside data-paint=\"#abcdef\"></aside>\n<style>\n.panel { color: #123456; }\n</style>\n<div data-paint=\"#abcdef\"></div>",
            ),
            vec![(3, 17)]
        );
    }

    #[test]
    fn scans_style_content_on_the_opening_tag_line_without_scanning_surrounding_markup() {
        assert_eq!(
            component_colour_columns(
                "<aside data-paint=\"#abcdef\"></aside>\n<style>.panel { color: #123456; }\n</style><div data-paint=\"#abcdef\"></div>",
            ),
            vec![(2, 24)]
        );
    }

    #[test]
    fn scans_a_self_contained_style_line_without_scanning_following_markup() {
        assert_eq!(
            component_colour_columns(
                "<style>.panel { color: #123456; }</style><div data-paint=\"#abcdef\"></div>\n<aside data-paint=\"#abcdef\"></aside>",
            ),
            vec![(1, 24)]
        );
    }

    #[test]
    fn scans_a_multiline_style_opening_tag_without_scanning_its_attributes_or_markup() {
        assert_eq!(
            component_colour_columns(
                "<style\n  data-paint=\"#abcdef\"\n  lang=\"css\">\n.panel { color: #123456; }\n</style>\n<div data-paint=\"#abcdef\"></div>",
            ),
            vec![(4, 17)]
        );
    }

    #[test]
    fn stops_at_a_closing_style_tag_with_markup_trailing_on_its_line() {
        assert_eq!(
            component_colour_columns(
                "<style>\n.panel { color: #123456; }</style><div data-paint=\"#abcdef\"></div>\n<aside data-paint=\"#abcdef\"></aside>",
            ),
            vec![(2, 17)]
        );
    }

    #[test]
    fn does_not_scan_a_component_without_a_style_block() {
        assert_eq!(
            component_colour_columns(
                "<div data-paint=\"#abcdef\">#123456</div>\n<span style=\"color: rgba(0, 0, 0, 0.4)\"></span>",
            ),
            Vec::<(usize, usize)>::new()
        );
    }

    #[test]
    fn keeps_a_quoted_greater_than_sign_in_a_style_attribute_outside_the_style_region() {
        assert_eq!(
            component_colour_columns(
                "<style data-label=\"a > #abcdef\">\n.panel { color: #123456; }\n</style>\n<div data-paint=\"#abcdef\"></div>",
            ),
            vec![(2, 17)]
        );
    }

    #[test]
    fn detects_valid_rgba_spellings_inside_style_regions() {
        let colours = component_colour_columns(
            "<style>\n.panel {\n  box-shadow: RGBA(0, 0, 0, 0.4);\n  border: rgba(0 0 0 / 0.4);\n  color: rgba(0, 0, 0);\n}\n</style><div data-paint=\"#abcdef\"></div>",
        );

        assert_eq!(colours, vec![(3, 15), (4, 11), (5, 10)]);
    }
}
