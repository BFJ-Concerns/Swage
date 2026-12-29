//! Only the target can end the privileged process group. Stop closes
//! its control stream and waits briefly for evidence, independently of
//! how long a package transaction needs to wind down.

use std::io::{self, PipeWriter, Write};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use swage_core::ToolError;
use swage_tool::context::ToolContext;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, Command};
use tokio::time::Instant;

use super::super::program_output::{Capture, report_streams};
use super::super::{attend_program, program_stop};
use super::{NAME, Request, failed, target};

pub(super) async fn run(
    mut process: Command,
    control: PipeWriter,
    request: &Request,
    cap: usize,
    ctx: &dyn ToolContext,
) -> Result<Value, ToolError> {
    let mut attended = attend_program(ctx, NAME)?;
    let mut child = process
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| failed(format!("Could not start the administrator command: {e}")))?;
    let mut stdout = Capture::sharing(cap, "stdout.txt");
    let mut stderr = Capture::sharing(cap, "stderr.txt");
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let limit = async {
        match request.timeout_secs {
            Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(limit);
    // A detached process can keep a descriptor even after the helper
    // exits. Observe the status immediately and bound only the drain.
    let mut incomplete = false;
    let end = {
        let mut reads = Box::pin(async {
            tokio::try_join!(stdout.read(ctx, &mut out), stderr.read(ctx, &mut err))
        });
        let mut stopped = Box::pin(program_stop(&mut attended));
        tokio::select! {
            biased;
            status = child.wait() => {
                incomplete = tokio::select! {
                    biased;
                    drained = tokio::time::timeout(Duration::from_secs(1), reads) => {
                        !matches!(drained, Ok(Ok(_)))
                    }
                    _ = stopped => true,
                };
                status.map_or_else(End::Lost, End::Exit)
            }
            drained = &mut reads => match drained {
                Err(error) => End::Lost(error),
                Ok(_) => tokio::select! {
                    biased;
                    status = child.wait() => status.map_or_else(End::Lost, End::Exit),
                    by = stopped => End::Stop(by),
                    () = limit => End::Limit,
                },
            },
            by = &mut stopped => End::Stop(by),
            () = &mut limit => End::Limit,
        }
    };
    let remote = request.machine.is_some();
    let mut result = match end {
        End::Exit(status) if confirmed(status, remote) => {
            let mut result = json!({"success": status.success(), "exit_code": status.code()});
            if !status.success() {
                result["diagnostic"] = json!(format!("Administrator command ended with {status}."));
            }
            result
        }
        End::Stop(by) => {
            // Leave half the Stop budget for recording the answer.
            let now = Instant::now();
            let by = now + by.saturating_duration_since(now) / 2;
            let state = stop(control, &mut child, &mut err, remote, by).await;
            let mut result = interrupted("Stop requested.", state);
            result["stopped"] = json!(true);
            result
        }
        End::Limit => {
            let by = Instant::now() + Duration::from_millis(100);
            let state = stop(control, &mut child, &mut err, remote, by).await;
            let mut result =
                interrupted("The administrator command reached its time limit.", state);
            result["timed_out"] = json!(true);
            result["timeout_secs"] = json!(request.timeout_secs);
            result
        }
        End::Lost(error) => {
            drop(control);
            let mut result = interrupted("Could not collect the command result.", "unconfirmed");
            result["output_incomplete"] = json!(error.to_string());
            result
        }
        End::Exit(_) => interrupted(
            "Lost contact with the administrator command.",
            "unconfirmed",
        ),
    };
    // Only the process status determines success. A target-side drain
    // warning can also mark the output partial, even when SSH got EOF.
    if incomplete || stderr.ends_with(target::INCOMPLETE.as_bytes()) {
        result["partial"] = json!(true);
        result["output_incomplete"] = json!("Output collection ended before both streams closed.");
    }
    report_streams(ctx, stdout, stderr, cap, &mut result).await;
    if let Some(stop) = attended {
        stop.answered();
    }
    Ok(result)
}

enum End {
    Exit(ExitStatus),
    Stop(Instant),
    Limit,
    Lost(io::Error),
}

fn interrupted(reason: &str, termination: &str) -> Value {
    let status = match termination {
        "ended" => "The command ended.",
        "ending" => "The command was still ending when Swage last heard from it.",
        _ => "The command may still be running.",
    };
    json!({
        "success": false, "exit_code": null, "partial": true,
        "termination": termination, "diagnostic": format!("{reason} {status}")
    })
}

// SSH reserves 255 for a lost connection. A remote program can also
// return 255, so neither the fact of exit nor its code is certain.
fn confirmed(status: ExitStatus, remote: bool) -> bool {
    status.code().is_some_and(|code| !remote || code != 255)
}

async fn stop(
    mut control: PipeWriter,
    child: &mut Child,
    err: &mut ChildStderr,
    remote: bool,
    by: Instant,
) -> &'static str {
    // Only the watcher sees this fresh receipt. Output collection has
    // already stopped, so its reply cannot appear in the saved streams.
    let receipt = uuid::Uuid::new_v4().to_string();
    let sent = writeln!(control, "{receipt}").is_ok();
    drop(control);
    let mut reply = Vec::new();
    let mut bounded = err.take(64 * 1024);
    let read = tokio::time::timeout_at(by, bounded.read_to_end(&mut reply)).await;
    let acknowledged = sent
        && !matches!(read, Ok(Err(_)))
        && reply
            .windows(receipt.len())
            .any(|w| w == receipt.as_bytes());
    match tokio::time::timeout_at(by, child.wait()).await {
        Ok(Ok(status)) if confirmed(status, remote) => "ended",
        Err(_) if acknowledged => "ending",
        _ => "unconfirmed",
    }
}
