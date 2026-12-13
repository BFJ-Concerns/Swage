//! Drain both pipes even after filling the inline budget. Keep the capture
//! outside the read futures so a deadline cannot discard what we have read.

use std::collections::VecDeque;
use std::io;

use serde_json::{Value, json};
use swage_tool::context::ToolContext;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::tool::workspace::{
    PendingToolOutput, create_pending_tool_output_artifact, tool_output_artifact_path,
};

#[derive(Default)]
pub(super) struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
    artifact: Option<(String, PendingToolOutput)>,
    artifact_error: Option<io::Error>,
}

impl Capture {
    pub(super) fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    pub(super) async fn read(
        &mut self,
        ctx: &dyn ToolContext,
        mut reader: impl AsyncReadExt + Unpin,
        cap: usize,
        filename: &str,
    ) -> io::Result<()> {
        let head_limit = cap.div_ceil(2);
        let tail_limit = cap / 2;
        let mut tmp = [0u8; 8192];
        let mut artifact = None;
        loop {
            let n = reader.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            let previous = self.total_bytes;
            self.total_bytes += n;
            let prefix = (head_limit - self.head.len()).min(n);
            self.head.extend_from_slice(&tmp[..prefix]);
            let rest = &tmp[prefix..n];
            let recent = &rest[rest.len().saturating_sub(tail_limit)..];
            self.tail
                .drain(..(self.tail.len() + recent.len()).saturating_sub(tail_limit));
            self.tail.extend(recent);

            // Up to half the budget is guaranteed inline. Spill only when
            // the other stream could push this one over its share.
            if previous <= tail_limit && self.total_bytes > tail_limit {
                let path = tool_output_artifact_path(ctx, filename);
                match create_pending_tool_output_artifact(ctx, &path.absolute).await {
                    Ok((mut file, pending)) => match file.write_all(&self.head[..previous]).await {
                        Ok(()) => artifact = Some((file, path.reported, pending)),
                        Err(error) => self.artifact_error = Some(error),
                    },
                    Err(error) => self.artifact_error = Some(error),
                }
            }
            if let Some((file, _, _)) = &mut artifact
                && let Err(error) = file.write_all(&tmp[..n]).await
            {
                self.artifact_error = Some(error);
                artifact = None;
            }
        }

        if let Some((mut file, path, pending)) = artifact {
            match file.flush().await {
                Ok(()) => self.artifact = Some((path, pending)),
                Err(error) => self.artifact_error = Some(error),
            }
        }
        Ok(())
    }

    fn report(mut self, stream: &str, kept: usize, result: &mut Value) -> String {
        if self.total_bytes <= kept {
            self.head.extend(self.tail);
            return String::from_utf8_lossy(&self.head).into_owned();
        }

        result[format!("{stream}_truncated")] = json!(true);
        result[format!("{stream}_total_bytes")] = json!(self.total_bytes);
        if let Some((path, pending)) = self.artifact {
            pending.commit();
            result[format!("{stream}_artifact_path")] = json!(path);
            result[format!("{stream}_follow_up")] = json!({
                "tool": "file_read", "arguments": { "path": path }
            });
        } else {
            result[format!("{stream}_artifact_error")] = json!(self.artifact_error.map_or_else(
                || "Output collection was interrupted".to_owned(),
                |e| e.to_string()
            ));
        }

        let tail_kept = kept / 2;
        // A tail smaller than its final share is contiguous with the head.
        let missing_tail = tail_kept.saturating_sub(self.tail.len());
        for &byte in self.head.iter().rev().take(missing_tail) {
            self.tail.push_front(byte);
        }
        self.tail.drain(..self.tail.len().saturating_sub(tail_kept));
        let head = String::from_utf8_lossy(&self.head[..kept.div_ceil(2)]);
        let tail = String::from_utf8_lossy(self.tail.make_contiguous());
        let omitted = self.total_bytes - kept;
        format!(
            "{head}\n[{stream} cut here: {omitted} of {} bytes left out]\n{tail}",
            self.total_bytes
        )
    }
}

pub(super) fn report_streams(stdout: Capture, stderr: Capture, cap: usize, result: &mut Value) {
    let total = stdout.total_bytes + stderr.total_bytes;
    if total > cap {
        result["truncated"] = json!(true);
        result["total_bytes"] = json!(total);
    }
    let (out, err) = share_output_limit(stdout.total_bytes, stderr.total_bytes, cap);
    let mut output = stdout.report("stdout", out, result);
    let errors = stderr.report("stderr", err, result);
    if !errors.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str("stderr: ");
        output.push_str(&errors);
    }
    result["output"] = Value::String(output);
}

/// How many bytes of each stream fit under `cap` together. Both are kept
/// whole when they fit. Otherwise the smaller is kept whole where it is
/// within half the limit and the other takes the rest, and two streams
/// that are both over half take half each.
pub(super) fn share_output_limit(stdout: usize, stderr: usize, cap: usize) -> (usize, usize) {
    if stdout + stderr <= cap {
        return (stdout, stderr);
    }
    let half = cap / 2;
    if stdout <= half {
        (stdout, cap - stdout)
    } else if stderr <= half {
        (cap - stderr, stderr)
    } else {
        (cap - half, half)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spilling_after_multiple_reads_saves_the_entire_prefix_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let input = "abcdef".repeat(7000);
        let mut stream = Capture::default();
        stream
            .read(&ctx, input.as_bytes(), 32_000, "stdout.txt")
            .await
            .unwrap();
        let mut result = json!({});
        let text = stream.report("stdout", 32_000, &mut result);
        assert!(text.starts_with(&input[..16_000]));
        assert!(text.ends_with(&input[input.len() - 16_000..]));
        let path = result["stdout_artifact_path"].as_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            input
        );
    }
}
