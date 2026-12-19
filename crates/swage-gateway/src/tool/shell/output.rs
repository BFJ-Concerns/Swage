//! Drain both pipes even after filling the inline budget. Keep the capture
//! outside the read futures so a deadline cannot discard what we have read.

use std::collections::VecDeque;
use std::io;

use serde_json::{Value, json};
use swage_tool::context::ToolContext;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::tool::workspace::{
    OutputSample, PendingToolOutput, create_pending_tool_output_artifact, tool_output_artifact_path,
};

#[derive(Default)]
pub(super) struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
    sample: OutputSample,
    artifact: Option<(tokio::fs::File, String, PendingToolOutput)>,
    unwritten: bytes::BytesMut,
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
        loop {
            let n = reader.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            self.sample.record(&tmp[..n]);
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
                    Ok((file, pending)) => {
                        self.artifact = Some((file, path.reported, pending));
                        self.unwritten.extend_from_slice(&self.head[..previous]);
                    }
                    Err(error) => self.artifact_error = Some(error),
                }
            }
            if self.artifact.is_some() {
                self.unwritten.extend_from_slice(&tmp[..n]);
                self.write_pending().await;
            }
        }
        Ok(())
    }

    // The drain deadline may interrupt a write. write_all_buf advances the
    // buffer by exactly what the file accepted, so report can finish it.
    async fn write_pending(&mut self) {
        if let Some((file, _, _)) = &mut self.artifact
            && let Err(error) = file.write_all_buf(&mut self.unwritten).await
        {
            self.artifact_error = Some(error);
            self.artifact = None;
        }
    }

    async fn report(mut self, stream: &str, kept: usize, result: &mut Value) -> String {
        if self.total_bytes <= kept {
            self.head.extend(self.tail);
            return String::from_utf8_lossy(&self.head).into_owned();
        }

        result[format!("{stream}_truncated")] = json!(true);
        result[format!("{stream}_total_bytes")] = json!(self.total_bytes);
        self.write_pending().await;
        if let Some((file, _, _)) = &mut self.artifact
            && let Err(error) = file.flush().await
        {
            self.artifact_error = Some(error);
            self.artifact = None;
        }
        if let Some((_, path, pending)) = self.artifact {
            pending.commit();
            result[format!("{stream}_artifact_path")] = json!(path);
            if self.sample.is_text() {
                result[format!("{stream}_follow_up")] = json!({
                    "tool": "file_read", "arguments": { "path": path }
                });
            }
        } else {
            result["partial"] = json!(true);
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

pub(super) async fn report_streams(
    stdout: Capture,
    stderr: Capture,
    cap: usize,
    result: &mut Value,
) {
    let total = stdout.total_bytes + stderr.total_bytes;
    if total > cap {
        result["truncated"] = json!(true);
        result["total_bytes"] = json!(total);
    }
    let (out, err) = share_output_limit(stdout.total_bytes, stderr.total_bytes, cap);
    let mut output = stdout.report("stdout", out, result).await;
    let errors = stderr.report("stderr", err, result).await;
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
    async fn a_pipe_still_open_at_the_drain_deadline_keeps_its_saved_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let (mut writer, reader) = tokio::io::duplex(32);
        writer.write_all(b"unfinished output").await.unwrap();
        let mut stream = Capture::default();
        let read = stream.read(&ctx, reader, 8, "stdout.txt");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), read)
                .await
                .is_err()
        );
        let mut result = json!({});
        let text = stream.report("stdout", 8, &mut result).await;
        assert!(text.starts_with("unfi"));
        let path = result["stdout_follow_up"]["arguments"]["path"]
            .as_str()
            .unwrap();
        assert_eq!(
            std::fs::read(dir.path().join(path)).unwrap(),
            b"unfinished output"
        );
        drop(writer);
    }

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
        let text = stream.report("stdout", 32_000, &mut result).await;
        assert!(text.starts_with(&input[..16_000]));
        assert!(text.ends_with(&input[input.len() - 16_000..]));
        let path = result["stdout_artifact_path"].as_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            input
        );
    }
}
