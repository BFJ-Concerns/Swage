//! The target cannot launch until the gateway answers its readiness report.
//! After that point only the target can confirm what happened. Its reports
//! travel beside stderr, so keep draining both streams through a Stop.

use std::io::{self, PipeWriter, Write};
use std::time::Duration;

use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::conversation::{ToolExecution, ToolExecutionStage};
use swage_tool::context::ToolContext;
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, Command};
use tokio::time::Instant;

use super::super::program_output::{Capture, report_streams};
use super::super::{attend_program, program_stop};
use super::{NAME, Request, failed};

#[derive(Clone, Copy)]
enum Phase {
    Preparing,
    HandedOver,
    Running,
    Ending,
    Exited(i32),
}

impl Phase {
    fn detail(self) -> String {
        match self {
            Self::Preparing => "The administrator command did not run.".into(),
            Self::HandedOver => {
                "Swage could not confirm whether the administrator command started.".into()
            }
            Self::Running => "The administrator command may still be running.".into(),
            Self::Ending => {
                "The administrator command was still ending when Swage last heard from it.".into()
            }
            Self::Exited(code) => format!("The administrator command ended with exit code {code}."),
        }
    }

    fn execution(self) -> ToolExecution {
        match self {
            Phase::Preparing => ToolExecution::cancelled(false),
            Phase::HandedOver => ToolExecution {
                stage: ToolExecutionStage::Unknown,
                ..ToolExecution::cancelled(true)
            },
            Phase::Running | Phase::Ending => ToolExecution::cancelled(true),
            Phase::Exited(0) => ToolExecution::succeeded(),
            Phase::Exited(_) => ToolExecution::failed(),
        }
    }
}

pub(super) fn outcome(result: &Value) -> ToolExecution {
    let phase = if result["not_started"] == true {
        Phase::Preparing
    } else if let Some(code) = result["exit_code"]
        .as_i64()
        .and_then(|v| i32::try_from(v).ok())
    {
        Phase::Exited(code)
    } else if result["start_unknown"] == true {
        Phase::HandedOver
    } else if result["termination"] == "ending" {
        Phase::Ending
    } else {
        Phase::Running
    };
    ToolExecution {
        outcome: super::super::program_outcome(result).outcome,
        ..phase.execution()
    }
}

struct Account {
    phase: Phase,
    control: Option<PipeWriter>,
    marker: Vec<u8>,
    pending: Vec<u8>,
    incomplete: bool,
    complete: bool,
}

impl Account {
    fn observe(&mut self, ctx: &dyn ToolContext, message: &[u8]) {
        match message {
            b"ready" => {
                if let Some(control) = &mut self.control
                    && control.write_all(b"G").is_ok()
                {
                    self.phase = Phase::HandedOver;
                }
            }
            b"started" => {
                self.phase = Phase::Running;
                ctx.mark_execution_started();
            }
            b"refused" => self.phase = Phase::Preparing,
            b"ending" => self.phase = Phase::Ending,
            b"complete" => {
                self.complete = true;
                return;
            }
            _ => {
                if let Some(code) = std::str::from_utf8(message)
                    .ok()
                    .and_then(|v| v.parse().ok())
                {
                    self.phase = Phase::Exited(code);
                }
            }
        }
        // If saving the output or an after-run hook outlasts the stop,
        // the conversation still has the last acknowledgement and code.
        if let Some(progress) = ctx.call_progress() {
            progress.report(self.phase.detail());
        }
        if let Some(stop) = ctx.call_stop() {
            stop.report_execution(self.phase.execution());
        }
    }

    // Reports are short, atomic writes from the sole stderr relay. Only
    // hold back a possible split report. Ordinary diagnostics need no
    // newline and may be binary.
    async fn diagnostics(
        &mut self,
        ctx: &dyn ToolContext,
        err: &mut ChildStderr,
        capture: &mut Capture,
    ) -> io::Result<()> {
        let mut buf = vec![0; 8192];
        loop {
            let n = err.read(&mut buf).await?;
            self.pending.extend_from_slice(&buf[..n]);
            let bytes = std::mem::take(&mut self.pending);
            let mut rest = bytes.as_slice();
            let mut output = Vec::new();
            while let Some(at) = rest.iter().position(|b| *b == self.marker[0]) {
                output.extend_from_slice(&rest[..at]);
                rest = &rest[at..];
                if let Some(body) = rest.strip_prefix(self.marker.as_slice())
                    && let Some(end) = body.iter().take(16).position(|b| *b == b'\n')
                {
                    self.observe(ctx, &body[..end]);
                    rest = &body[end + 1..];
                } else if rest.len() < self.marker.len() + 16
                    && (self.marker.starts_with(rest) || rest.starts_with(&self.marker))
                {
                    if n != 0 {
                        self.pending.extend_from_slice(rest);
                    } else if !rest.starts_with(&self.marker) {
                        output.extend_from_slice(rest);
                    }
                    rest = &[];
                    break;
                } else {
                    output.push(rest[0]);
                    rest = &rest[1..];
                }
            }
            output.extend_from_slice(rest);
            capture.push(ctx, &output).await;
            if n == 0 {
                return Ok(());
            }
        }
    }

    fn result(&self, reason: Option<&str>) -> Value {
        let mut result = json!({"success": false, "exit_code": null});
        match self.phase {
            Phase::Preparing => {
                result["not_started"] = json!(true);
            }
            Phase::Exited(code) => {
                result["success"] = json!(code == 0);
                result["exit_code"] = json!(code);
                if reason.is_some() {
                    result["termination"] = json!("ended");
                }
            }
            Phase::Ending => {
                result["termination"] = json!("ending");
            }
            Phase::Running | Phase::HandedOver => {
                if matches!(self.phase, Phase::HandedOver) {
                    result["start_unknown"] = json!(true);
                }
                result["termination"] = json!("unconfirmed");
            }
        }
        if reason.is_some() || result["success"] != true {
            let prefix = match (reason, self.phase) {
                (Some(reason), _) => reason,
                (_, Phase::Running | Phase::HandedOver) => "Lost contact. ",
                _ => "",
            };
            result["diagnostic"] = json!(format!("{prefix}{}", self.phase.detail()));
        }
        if reason.is_some() {
            result["partial"] = json!(true);
        }
        if self.incomplete || (!self.complete && !matches!(self.phase, Phase::Preparing)) {
            result["partial"] = json!(true);
            result["output_incomplete"] =
                json!("Output collection ended before both streams closed.");
        }
        result
    }
}

pub(super) async fn run(
    mut process: Command,
    control: PipeWriter,
    tag: &str,
    request: &Request,
    cap: usize,
    ctx: &dyn ToolContext,
) -> Result<Value, ToolError> {
    let mut attended = attend_program(ctx, NAME)?;
    let mut helper = super::target::Helper::spawn(&mut process)
        .map_err(|e| failed(format!("Could not start the administrator command: {e}")))?;
    let child = &mut helper.child;
    let mut stdout = Capture::sharing(cap, "stdout.txt");
    let mut stderr = Capture::sharing(cap, "stderr.txt");
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let mut account = Account {
        phase: Phase::Preparing,
        control: Some(control),
        marker: format!("\x1e{tag}:").into_bytes(),
        pending: Vec::new(),
        incomplete: false,
        complete: false,
    };
    let limit = async {
        match request.timeout_secs {
            Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(limit);
    let mut deadline = None;
    let mut reason = None;
    let mut exited = false;
    let mut drained = false;
    let mut stopped = false;
    let mut timed_out = false;
    while !exited || !drained {
        let until = async move {
            match deadline {
                Some(by) => tokio::time::sleep_until(by).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            by = program_stop(&mut attended), if !stopped => {
                account.control.take();
                stopped = true;
                reason = Some("Stop requested. ");
                let now = Instant::now();
                deadline = Some(now + by.saturating_duration_since(now) / 2);
            }
            () = &mut limit, if !stopped && !timed_out => {
                account.control.take();
                timed_out = true;
                reason = Some("The time limit was reached. ");
                deadline = Some(Instant::now() + Duration::from_millis(100));
            }
            () = until => {
                account.incomplete |= !drained;
                break;
            }
            status = child.wait(), if !exited => {
                exited = true;
                if status.is_err() {account.incomplete = true;}
                deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
            }
            read = async { tokio::try_join!(
                stdout.read(ctx, &mut out),
                account.diagnostics(ctx, &mut err, &mut stderr)
            ) }, if !drained => {
                drained = true;
                if read.is_err() {
                    account.incomplete = true;
                    break;
                }
            }
        }
    }
    account.control.take();
    if !account.pending.starts_with(&account.marker) {
        stderr.push(ctx, &account.pending).await;
    }
    let mut result = account.result(reason);
    if stopped {
        result["stopped"] = json!(true);
    }
    if timed_out {
        result["timed_out"] = json!(true);
        result["timeout_secs"] = json!(request.timeout_secs);
    }
    report_streams(ctx, stdout, stderr, cap, &mut result).await;
    if let Some(stop) = attended {
        stop.answered();
    }
    Ok(result)
}
