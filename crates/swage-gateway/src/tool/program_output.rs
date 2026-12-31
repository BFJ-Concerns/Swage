//! What a program wrote, as `shell` and `python_execute` keep it: a bounded
//! part in memory for the result, and everything, byte for byte, in a saved
//! file once it is too long to return whole or is not UTF-8, which the
//! result can only show with its bytes replaced. A stream is drained to its end
//! even after the inline part is full. The capture lives outside the read
//! futures, so a deadline that drops a read keeps what was read.

use std::collections::VecDeque;
use std::io;

use serde_json::{Value, json};
use swage_tool::context::ToolContext;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use swage_core::secret_masking::whole_characters;

use super::cut_edges::{AROUND, LeftOutMiddle, TextCut, left_out_note, note_cut};
use super::workspace::{
    OutputSample, PendingToolOutput, create_pending_tool_output_artifact, tool_output_artifact_path,
};

type Opening =
    futures::future::BoxFuture<'static, io::Result<(tokio::fs::File, PendingToolOutput)>>;

pub(super) struct Capture {
    /// How many of the first bytes are kept in memory.
    head_limit: usize,
    /// How many of the last bytes are kept in memory.
    tail_limit: usize,
    /// How long the stream may grow before it is saved to a file.
    spill_after: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
    sample: OutputSample,
    /// Whether the stream is to be saved. From then on `unwritten` holds
    /// every byte read that the file does not hold yet.
    saving: bool,
    opening: Option<(Opening, String)>,
    artifact: Option<(tokio::fs::File, String, PendingToolOutput)>,
    unwritten: bytes::BytesMut,
    artifact_error: Option<io::Error>,
    /// The end of a character the stream has not finished yet.
    utf8_carry: Vec<u8>,
    /// Whether the stream holds bytes that are not UTF-8.
    not_utf8: bool,
    /// The name the stream is saved under.
    filename: &'static str,
}

impl Capture {
    fn new(
        head_limit: usize,
        tail_limit: usize,
        spill_after: usize,
        filename: &'static str,
    ) -> Self {
        // The saved file starts with the bytes held so far.
        debug_assert!(head_limit >= spill_after);
        Self {
            head_limit,
            tail_limit,
            spill_after,
            head: Vec::new(),
            tail: VecDeque::new(),
            total_bytes: 0,
            sample: OutputSample::default(),
            saving: false,
            opening: None,
            artifact: None,
            unwritten: bytes::BytesMut::new(),
            artifact_error: None,
            utf8_carry: Vec::new(),
            not_utf8: false,
            filename,
        }
    }

    /// One of a command's two streams, which share `cap` between them
    /// ([`report_streams`]): its beginning and end are kept, with what
    /// precedes the end, and it is saved once the other stream could push it
    /// over its share.
    pub(super) fn sharing(cap: usize, filename: &'static str) -> Self {
        Self::new(cap.div_ceil(2), cap / 2 + AROUND, cap / 2, filename)
    }

    /// A stream returned from its beginning up to `cap` bytes
    /// ([`Capture::report_leading`]), and saved once it is longer.
    pub(super) fn leading(cap: usize, filename: &'static str) -> Self {
        // Enough past the limit to finish a character the limit splits.
        Self::new(cap + 4, 0, cap, filename)
    }

    /// A bounded read of an existing file needs no second saved copy.
    pub(super) fn page_bytes(&self) -> &[u8] {
        &self.head
    }

    pub(super) fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    pub(super) async fn read(
        &mut self,
        ctx: &dyn ToolContext,
        mut reader: impl AsyncReadExt + Unpin,
    ) -> io::Result<()> {
        let mut tmp = [0u8; 8192];
        loop {
            let n = reader.read(&mut tmp).await?;
            if n == 0 {
                return Ok(());
            }
            self.push(ctx, &tmp[..n]).await;
        }
    }

    // Keep the entire chunk before the first await, including when the
    // caller has removed control messages from a stream.
    pub(super) async fn push(&mut self, ctx: &dyn ToolContext, chunk: &[u8]) {
        let (head_limit, tail_limit) = (self.head_limit, self.tail_limit);
        let n = chunk.len();
        let previous = self.total_bytes;
        let was_utf8 = !self.not_utf8;
        self.sample.record(chunk);
        self.check_utf8(chunk);
        self.total_bytes += n;
        let prefix = (head_limit - self.head.len()).min(n);
        self.head.extend_from_slice(&chunk[..prefix]);
        let rest = &chunk[prefix..n];
        let recent = &rest[rest.len().saturating_sub(tail_limit)..];
        self.tail
            .drain(..(self.tail.len() + recent.len()).saturating_sub(tail_limit));
        self.tail.extend(recent);

        let too_long = previous <= self.spill_after && self.total_bytes > self.spill_after;
        if too_long || (was_utf8 && self.not_utf8) {
            self.save(previous);
        }
        if self.saving && self.artifact_error.is_none() {
            self.unwritten.extend_from_slice(chunk);
            self.write_pending(ctx).await;
        }
    }

    /// Mark the stream to be saved, starting with the `previous` bytes read
    /// so far, all of them still held: a stream is saved no later than when
    /// it passes `spill_after`, which is within what the head holds. Nothing
    /// here waits, so a read dropped at any later point leaves every byte it
    /// counted either in the file or in `unwritten`.
    fn save(&mut self, previous: usize) {
        if !self.saving && self.artifact_error.is_none() {
            self.saving = true;
            self.unwritten.extend_from_slice(&self.head[..previous]);
        }
    }

    /// Collection is over, at the stream's end or cut short: a character
    /// the stream never finished is not UTF-8, and its bytes are saved.
    fn settle(&mut self) {
        if !self.not_utf8 && !self.utf8_carry.is_empty() {
            self.not_utf8 = true;
            self.save(self.total_bytes);
        }
    }

    fn check_utf8(&mut self, bytes: &[u8]) {
        if self.not_utf8 {
            return;
        }
        let mut pending = std::mem::take(&mut self.utf8_carry);
        pending.extend_from_slice(bytes);
        if let Err(error) = std::str::from_utf8(&pending) {
            match error.error_len() {
                Some(_) => self.not_utf8 = true,
                None => self.utf8_carry = pending[error.valid_up_to()..].to_vec(),
            }
        }
    }

    /// Finish writing the saved file, answering its reported path, or
    /// `None` where it could not be saved.
    async fn flush_artifact(&mut self, ctx: &dyn ToolContext) -> Option<String> {
        self.write_pending(ctx).await;
        if let Some((file, _, _)) = &mut self.artifact
            && let Err(error) = file.flush().await
        {
            self.fail(error);
        }
        self.artifact.as_ref().map(|(_, path, _)| path.clone())
    }

    // Only hand off the cleanup guard once the entire result is ready.
    // A direct caller can lose the future during the second stream too.
    fn retain(self, ctx: &dyn ToolContext, stream: &str, result: &Value) {
        let pointer = format!("/{stream}_artifact_path");
        if let Some((_, path, pending)) = self.artifact
            && result.pointer(&pointer).and_then(Value::as_str) == Some(&path)
        {
            swage_tool::output::keep_with_result(ctx, &pointer, &path, move || pending.commit());
        }
    }

    /// For a stream returned whole whose bytes are not all UTF-8: where the
    /// exact bytes were saved, and that they are not UTF-8.
    async fn report_exact_bytes(
        &mut self,
        ctx: &dyn ToolContext,
        stream: &str,
        result: &mut Value,
    ) {
        if !self.not_utf8 {
            return;
        }
        result[format!("{stream}_not_utf8")] = json!(true);
        match self.flush_artifact(ctx).await {
            Some(path) => result[format!("{stream}_artifact_path")] = json!(path),
            None => {
                result["partial"] = json!(true);
                result[format!("{stream}_artifact_error")] = json!(format!(
                    "The exact bytes could not be saved: {}",
                    self.artifact_error.take().map_or_else(
                        || "output collection was interrupted".to_owned(),
                        |error| error.to_string()
                    )
                ));
            }
        }
    }

    // The drain deadline may interrupt the file's creation or a write. The
    // bytes stay in `unwritten` until the file accepts them (write_all_buf
    // advances the buffer by exactly that), so report can finish either.
    async fn write_pending(&mut self, ctx: &dyn ToolContext) {
        if self.saving && self.artifact.is_none() && self.artifact_error.is_none() {
            // A cancelled await cannot cancel a blocking open. Keep its
            // future with the bytes, so a drain or report resumes the same
            // exclusive creation, even for a fixed turn and call ID.
            let (opening, _) = self.opening.get_or_insert_with(|| {
                let path = tool_output_artifact_path(ctx, self.filename);
                (
                    Box::pin(create_pending_tool_output_artifact(ctx, &path.absolute)),
                    path.reported,
                )
            });
            let opened = opening.await;
            let (_, path) = self.opening.take().expect("opening was just awaited");
            match opened {
                Ok((file, pending)) => self.artifact = Some((file, path, pending)),
                Err(error) => self.fail(error),
            }
        }
        if let Some((file, _, _)) = &mut self.artifact
            && let Err(error) = file.write_all_buf(&mut self.unwritten).await
        {
            self.fail(error);
        }
    }

    /// The file cannot be saved: drop it and what was waiting for it.
    fn fail(&mut self, error: io::Error) {
        self.artifact_error = Some(error);
        self.artifact = None;
        self.unwritten.clear();
    }

    /// The stream in at most `kept` bytes, and what of it was left out.
    async fn report(
        &mut self,
        ctx: &dyn ToolContext,
        stream: &str,
        kept: usize,
        broken_off: bool,
        result: &mut Value,
    ) -> (String, Option<LeftOutMiddle>) {
        self.settle();
        if self.total_bytes <= kept {
            self.report_exact_bytes(ctx, stream, result).await;
            self.head.extend(self.tail.drain(..));
            let said = shown_to_the_end(&self.head, broken_off);
            return (String::from_utf8_lossy(said).into_owned(), None);
        }

        result[format!("{stream}_truncated")] = json!(true);
        result[format!("{stream}_total_bytes")] = json!(self.total_bytes);
        if self.not_utf8 {
            result[format!("{stream}_not_utf8")] = json!(true);
        }
        let head = whole_characters(&self.head[..leading_cut(&self.head, kept.div_ceil(2))]);
        let from = head.len();
        if let Some(path) = self.flush_artifact(ctx).await {
            result[format!("{stream}_artifact_path")] = json!(path);
            if self.sample.is_text() {
                result[format!("{stream}_follow_up")] = json!({
                    "tool": "file_read", "arguments": { "path": path, "offset_bytes": from }
                });
            }
        } else {
            result["partial"] = json!(true);
            result[format!("{stream}_artifact_error")] =
                json!(self.artifact_error.take().map_or_else(
                    || "Output collection was interrupted".to_owned(),
                    |e| e.to_string()
                ));
        }

        let mut end = Vec::from(std::mem::take(&mut self.tail));
        if self.head.len() + end.len() == self.total_bytes {
            // Nothing was let go between them.
            end = [self.head.as_slice(), &end].concat();
        }
        let head = &self.head[..from];
        let rest_from = trailing_cut(&end, kept / 2);
        let rest = shown_to_the_end(&end[rest_from..], broken_off);
        let before_rest = &end[rest_from.saturating_sub(AROUND)..rest_from];
        let bytes = self.total_bytes - head.len() - rest.len();
        let replacement_widths = super::cut_edges::replacement_widths(&[head, rest]);
        let head = String::from_utf8_lossy(head);
        let rest = String::from_utf8_lossy(rest);
        let note = left_out_note(stream, bytes, self.total_bytes);
        let left_out = LeftOutMiddle {
            replacement_widths,
            stream: stream.to_owned(),
            note: head.len()..head.len() + note.len(),
            before_rest: String::from_utf8_lossy(before_rest).into_owned(),
            bytes,
            of: self.total_bytes,
        };
        (format!("{head}{note}{rest}"), Some(left_out))
    }
}

impl Capture {
    /// The stream as `python_execute` returns it: whole where it is within
    /// `limit`, and otherwise its beginning, cut at a character boundary,
    /// with the saved file and, where the file is text, the `file_read` call
    /// that carries on from the cut. `result` already says `partial` where the
    /// program was cut short.
    pub(super) async fn report_leading(
        mut self,
        ctx: &dyn ToolContext,
        limit: usize,
        result: &mut Value,
    ) {
        self.write_leading(ctx, limit, result).await;
        self.retain(ctx, "stdout", result);
    }

    async fn write_leading(&mut self, ctx: &dyn ToolContext, limit: usize, result: &mut Value) {
        self.settle();
        let broken_off = result["partial"] == true;
        if self.total_bytes <= limit {
            let said = shown_to_the_end(&self.head, broken_off);
            if broken_off {
                note_cut(
                    result,
                    TextCut::Leading {
                        replacement_widths: Vec::new(),
                    },
                );
            }
            result["output"] = json!(String::from_utf8_lossy(said));
            self.report_exact_bytes(ctx, "stdout", result).await;
            return;
        }
        let end = leading_cut(&self.head, limit);
        let said = shown_to_the_end(&self.head[..end], broken_off);
        if end < self.total_bytes || broken_off {
            note_cut(
                result,
                TextCut::Leading {
                    replacement_widths: super::cut_edges::replacement_widths(&[said]),
                },
            );
        }
        result["output"] = json!(String::from_utf8_lossy(said));
        result["truncated"] = json!(end < self.total_bytes);
        result["total_bytes"] = json!(self.total_bytes);
        if end == self.total_bytes {
            self.report_exact_bytes(ctx, "stdout", result).await;
            return;
        }
        if self.not_utf8 {
            result["stdout_not_utf8"] = json!(true);
        }
        let from = said.len();
        match self.flush_artifact(ctx).await {
            Some(path) => {
                result["stdout_artifact_path"] = json!(path);
                if self.sample.is_text() {
                    result["follow_up"] = json!({
                        "tool": "file_read",
                        "arguments": { "path": path, "offset_bytes": from }
                    });
                }
            }
            None => {
                result["partial"] = json!(true);
                result["stdout_artifact_error"] = json!(format!(
                    "The full output could not be saved: {}",
                    self.artifact_error.take().map_or_else(
                        || "output collection was interrupted".to_owned(),
                        |error| error.to_string()
                    )
                ));
            }
        }
    }
}

/// Where to cut `bytes` to return at most `limit` of them: before the
/// character the limit splits, or after the first character where that
/// one alone is longer than the limit.
fn leading_cut(bytes: &[u8], limit: usize) -> usize {
    // Decode invalid sequences the same way as the page that follows.
    // A stray continuation byte need not belong to the character before it.
    let mut end = 0;
    for chunk in bytes.utf8_chunks() {
        let text = chunk.valid();
        if end + text.len() > limit {
            let cut = end + text.floor_char_boundary(limit - end);
            return if cut == 0 {
                text.ceil_char_boundary(1)
            } else {
                cut
            };
        }
        end += text.len();
        let next = end + chunk.invalid().len();
        if next > limit {
            return if end == 0 { next } else { end };
        }
        end = next;
    }
    end
}

/// What is shown of `bytes`, the last a program said. One that was `broken_off`
/// can have been so inside a character.
fn shown_to_the_end(bytes: &[u8], broken_off: bool) -> &[u8] {
    if broken_off {
        whole_characters(bytes)
    } else {
        bytes
    }
}

/// Where to cut `bytes` to return at most the last `limit` of them, behind the
/// character the limit splits.
fn trailing_cut(bytes: &[u8], limit: usize) -> usize {
    let from = bytes.len().saturating_sub(limit);
    let split = bytes[from..]
        .iter()
        .take(3)
        .take_while(|&&byte| byte & 0b1100_0000 == 0b1000_0000)
        .count();
    from + split
}

/// A Python program's printout, read into a [`Capture`] for the call `ctx`
/// serves.
pub(super) struct Printout<'a> {
    pub(super) ctx: &'a dyn ToolContext,
    pub(super) capture: Capture,
}

#[async_trait::async_trait]
impl swage_python::PrintoutSink for Printout<'_> {
    async fn drain(
        &mut self,
        stream: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    ) -> io::Result<()> {
        self.capture.read(self.ctx, stream).await
    }
}

/// What a command wrote to its two streams, in `result`, which already says
/// `partial` where the command was cut short.
pub(super) async fn report_streams(
    ctx: &dyn ToolContext,
    mut stdout: Capture,
    stderr: Capture,
    cap: usize,
    result: &mut Value,
) {
    let broken_off = result["partial"] == true;
    let total = stdout.total_bytes + stderr.total_bytes;
    if total > cap {
        result["truncated"] = json!(true);
        result["total_bytes"] = json!(total);
    }
    let (out, err) = share_output_limit(stdout.total_bytes, stderr.total_bytes, cap);
    let (output, out_left) = stdout.report(ctx, "stdout", out, broken_off, result).await;
    note_stream(result, 0, output.len(), broken_off, out_left);
    stderr
        .finish_streams(ctx, err, output, broken_off, result)
        .await;
    stdout.retain(ctx, "stdout", result);
}

/// The saved file is already the full stdout artifact. Decode its page
/// before joining the streams so neither the private context around it
/// nor a second, truncated copy of the file can reach the caller.
pub(super) async fn report_page(
    ctx: &dyn ToolContext,
    page: super::lone_command::SavedPage,
    stdout: Capture,
    stderr: Capture,
    cap: usize,
    result: &mut Value,
) {
    let interrupted = result["partial"] == true || result["success"] != true;
    let bytes = stdout.page_bytes();
    let (out, err) = share_output_limit(page.available(bytes), stderr.total_bytes, cap);
    let mut fields = page.result(bytes, out, interrupted);
    let fields = fields.as_object_mut().expect("a file page is an object");
    let Some(Value::String(output)) = fields.remove("output") else {
        unreachable!("file pages have text output")
    };
    result
        .as_object_mut()
        .expect("command results are objects")
        .append(fields);
    stderr
        .finish_streams(ctx, err, output, interrupted, result)
        .await;
}

impl Capture {
    /// Append stderr after the decoded stdout, labelling the two streams
    /// for scripts and recording any cuts in their final positions.
    async fn finish_streams(
        mut self,
        ctx: &dyn ToolContext,
        limit: usize,
        mut output: String,
        broken_off: bool,
        result: &mut Value,
    ) {
        let (errors, err_left) = self.report(ctx, "stderr", limit, broken_off, result).await;
        let mislabelled = labelled_lines(&output);
        if mislabelled > 0 {
            result[STDOUT_LINES_LABELLED] = json!(mislabelled);
        }
        if !errors.is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(STDERR_LABEL);
            let from = output.len();
            output.push_str(&errors);
            note_stream(result, from, output.len(), broken_off, err_left);
        }
        result["output"] = Value::String(output);
        self.retain(ctx, "stderr", result);
    }
}

/// Say of the stream at `from..to` of the output where it was cut.
fn note_stream(
    result: &mut Value,
    from: usize,
    to: usize,
    broken_off: bool,
    mut middle: Option<LeftOutMiddle>,
) {
    if let Some(middle) = &mut middle {
        middle.note.start += from;
        middle.note.end += from;
    }
    if broken_off || middle.is_some() {
        let shown = from..to;
        note_cut(
            result,
            TextCut::Stream {
                shown,
                broken_off,
                middle,
            },
        );
    }
}

/// What stands before a command's errors in the one text of its two streams.
const STDERR_LABEL: &str = "stderr: ";

/// The result field that says how many lines of a command's ordinary output
/// begin as its errors do. Absent where none does.
const STDOUT_LINES_LABELLED: &str = "stdout_lines_starting_stderr";

/// Where each line of `text` that begins with [`STDERR_LABEL`] starts.
fn labelled_line_starts(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.match_indices(STDERR_LABEL)
        .map(|(at, _)| at)
        .filter(|&at| at == 0 || text.as_bytes()[at - 1] == b'\n')
}

fn labelled_lines(text: &str) -> usize {
    labelled_line_starts(text).count()
}

/// Keep a command's streams told apart ([`split_streams`]) in the `output` of
/// `result`, whose ordinary output was changed and now ends at `stdout_ends`.
pub(super) fn label_streams(result: &mut Value, output: &mut String, stdout_ends: usize) {
    let (stdout, errors) = output.split_at(stdout_ends);
    let labelled = labelled_lines(stdout);
    let joined = errors.starts_with(STDERR_LABEL) && !stdout.is_empty() && !stdout.ends_with('\n');
    if joined {
        output.insert(stdout_ends, '\n');
    }
    if labelled > 0 {
        result[STDOUT_LINES_LABELLED] = json!(labelled);
    } else if let Some(fields) = result.as_object_mut() {
        fields.remove(STDOUT_LINES_LABELLED);
    }
}

/// What a command wrote to each stream, from the result [`report_streams`]
/// filled in. The errors begin at the first labelled line that is not one of
/// the command's own.
pub(crate) fn split_streams(result: &Value) -> (&str, &str) {
    let output = result["output"].as_str().unwrap_or_default();
    let own = result[STDOUT_LINES_LABELLED].as_u64().unwrap_or(0);
    match labelled_line_starts(output).nth(own as usize) {
        Some(at) => (&output[..at], &output[at + STDERR_LABEL.len()..]),
        None => (output, ""),
    }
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
    async fn a_commands_two_streams_are_read_back_from_its_one_output() {
        let ctx = swage_tool::context::MockToolContext::new("agent-test", "sess-test");
        for (written, errors) in [
            ("", ""),
            ("two\nlines\n", ""),
            ("", "only this"),
            ("said\n", "went wrong\nbadly"),
            ("one stderr: in a line\n", ""),
            // Lines of its own that begin as its errors do.
            ("stderr: 3 warnings\nall sent\n", ""),
            ("stderr: 3\nstderr: 4\n", "stderr: and a real one"),
        ] {
            let mut streams = Vec::new();
            for text in [written, errors] {
                let mut capture = Capture::sharing(1_000, "stream.txt");
                capture.read(&ctx, text.as_bytes()).await.unwrap();
                streams.push(capture);
            }
            let (stderr, stdout) = (streams.pop().unwrap(), streams.pop().unwrap());
            let mut result = json!({});
            report_streams(&ctx, stdout, stderr, 1_000, &mut result).await;
            assert_eq!(split_streams(&result), (written, errors), "{result}");
        }
    }

    #[tokio::test]
    async fn saved_page_after_a_stray_byte_keeps_each_character_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let mut stream = Capture::leading(5, "stdout.txt");
        let bytes = b"A\xf0\x9f\x8d\x8e\x80 and some more text";
        stream.read(&ctx, &bytes[..]).await.unwrap();
        let mut result = json!({});
        stream.report_leading(&ctx, 5, &mut result).await;
        let reader = super::super::file_read::FileReadTool {
            max_output_bytes: 100,
        };
        use swage_tool::tool::Tool;
        let rest = reader
            .execute(result["follow_up"]["arguments"].clone(), &ctx)
            .await
            .unwrap();
        let joined =
            result["output"].as_str().unwrap().to_owned() + rest["output"].as_str().unwrap();
        assert_eq!(joined, String::from_utf8_lossy(bytes));
    }

    // The writer can put one more byte into the full pipe only once
    // the capture has consumed the input. Stop there with the pipe open.
    async fn interrupt_pipe(stream: &mut Capture, ctx: &dyn ToolContext, input: &[u8]) {
        let (mut writer, reader) = tokio::io::duplex(input.len());
        writer.write_all(input).await.unwrap();
        tokio::select! {
            biased;
            result = stream.read(ctx, reader) => panic!("open pipe ended: {result:?}"),
            sent = writer.write_all(b"!") => sent.unwrap(),
            () = tokio::time::sleep(crate::test_support::HANG_BOUND) => panic!("pipe was never read"),
        }
    }

    #[tokio::test]
    async fn a_pipe_still_open_at_the_drain_deadline_keeps_its_saved_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let mut stream = Capture::sharing(8, "stdout.txt");
        interrupt_pipe(&mut stream, &ctx, b"unfinished output").await;
        let mut result = json!({});
        let (text, _) = stream.report(&ctx, "stdout", 8, false, &mut result).await;
        assert!(text.starts_with("unfi"));
        let path = result["stdout_follow_up"]["arguments"]["path"]
            .as_str()
            .unwrap();
        assert_eq!(
            std::fs::read(dir.path().join(path)).unwrap(),
            b"unfinished output"
        );
    }

    // File creation and Tokio file writes both run on the blocking pool.
    // Occupy its only worker before reading from an immediately ready slice.
    // With a file already open, limit each write so the file accepts only
    // part of the chunk before it needs the worker again.
    async fn interrupt_file_io(stream: &mut Capture, ctx: &dyn ToolContext, input: &[u8]) {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let worker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = wait.recv();
        });
        ready.await.unwrap();
        tokio::select! {
            biased;
            result = stream.read(ctx, input) => panic!("file operation was not blocked: {result:?}"),
            () = std::future::ready(()) => {}
        }
        drop(release);
        worker.await.unwrap();
    }

    fn check_interrupted_capture(prefix: &[u8]) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let inputs: [&[u8]; 2] = [b"twenty bytes of text", b"twenty bytes of text\xc3"];
            for (input, leading) in inputs
                .into_iter()
                .flat_map(|input| [(input, false), (input, true)])
            {
                let dir = tempfile::tempdir().unwrap();
                let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
                ctx.working_directory = dir.path().into();
                let mut stream = if leading {
                    Capture::leading(4, "stdout.txt")
                } else {
                    Capture::sharing(8, "stdout.txt")
                };
                if !prefix.is_empty() {
                    stream.read(&ctx, prefix).await.unwrap();
                    let (file, _, _) = stream.artifact.as_mut().expect("prefix spilled to disk");
                    file.flush().await.unwrap();
                    file.set_max_buf_size(4);
                }
                interrupt_file_io(&mut stream, &ctx, input).await;
                let mut result = json!({});
                if leading {
                    stream.report_leading(&ctx, 4, &mut result).await;
                } else {
                    stream.report(&ctx, "stdout", 8, false, &mut result).await;
                }
                assert_eq!(result.get("partial"), None, "{result}");
                let path = result["stdout_artifact_path"].as_str().unwrap();
                assert_eq!(
                    std::fs::read(dir.path().join(path)).unwrap(),
                    [prefix, input].concat()
                );
            }
        });
    }

    #[test]
    fn a_read_dropped_while_its_file_opens_keeps_the_whole_chunk() {
        check_interrupted_capture(b"");
    }

    #[test]
    fn a_read_dropped_mid_write_keeps_what_it_read_in_the_file() {
        check_interrupted_capture(b"already on disk");
    }

    /// A read cut short part-way through a character, for either kind of
    /// capture, leaves a stream that is not UTF-8, saved as it was written.
    #[tokio::test]
    async fn a_read_cut_off_mid_character_is_saved_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        for leading in [false, true] {
            let mut stream = if leading {
                Capture::leading(100, "stdout.txt")
            } else {
                Capture::sharing(100, "stdout.txt")
            };
            interrupt_pipe(&mut stream, &ctx, b"caf\xc3").await;
            let mut result = json!({});
            if leading {
                stream.report_leading(&ctx, 100, &mut result).await;
            } else {
                stream.report(&ctx, "stdout", 100, false, &mut result).await;
            }
            assert_eq!(result["stdout_not_utf8"], true, "{result}");
            let path = result["stdout_artifact_path"].as_str().unwrap();
            assert_eq!(std::fs::read(dir.path().join(path)).unwrap(), b"caf\xc3");
        }
    }

    #[tokio::test]
    async fn spilling_after_multiple_reads_saves_the_entire_prefix_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = dir.path().into();
        let input = "abcdef".repeat(7000);
        let mut stream = Capture::sharing(32_000, "stdout.txt");
        stream.read(&ctx, input.as_bytes()).await.unwrap();
        let mut result = json!({});
        let (text, _) = stream
            .report(&ctx, "stdout", 32_000, false, &mut result)
            .await;
        assert!(text.starts_with(&input[..16_000]));
        assert!(text.ends_with(&input[input.len() - 16_000..]));
        let path = result["stdout_artifact_path"].as_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(path)).unwrap(),
            input
        );
    }

    #[tokio::test]
    async fn interrupted_opens_keep_both_streams_for_the_same_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.call_id = Some("one-command".into());
        ctx.working_directory = dir.path().into();
        let mut stdout = Capture::sharing(4, "stdout.txt");
        let mut stderr = Capture::sharing(4, "stderr.txt");
        let written = b"progress";
        let errors = b"diagnostic\xff";
        {
            let mut out = Box::pin(stdout.read(&ctx, written.as_slice()));
            let mut err = Box::pin(stderr.read(&ctx, errors.as_slice()));
            assert!(futures::poll!(out.as_mut()).is_pending());
            assert!(futures::poll!(err.as_mut()).is_pending());
            // Both exclusive creates have happened, but the readers
            // have not regained control when collection is cut short.
            let files = ["stdout.txt", "stderr.txt"]
                .map(|name| tool_output_artifact_path(&ctx, name).absolute);
            tokio::time::timeout(crate::test_support::HANG_BOUND, async {
                while !files.iter().all(|path| path.is_file()) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }
        let mut result = json!({});
        report_streams(&ctx, stdout, stderr, 4, &mut result).await;
        for (stream, bytes) in [
            ("stdout", written.as_slice()),
            ("stderr", errors.as_slice()),
        ] {
            let path = result[format!("{stream}_artifact_path")]
                .as_str()
                .expect("saved stream");
            assert_eq!(std::fs::read(dir.path().join(path)).unwrap(), bytes);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn losing_a_result_before_recording_removes_both_output_files() {
        let gateway = crate::question::fixture::started().await;
        let mut stop = swage_tool::call_stop::CallStop::default();
        let owner = swage_tool::output::PendingOutputs::track(&mut stop);
        let dir = tempfile::tempdir().unwrap();
        let mut base = swage_tool::context::MockToolContext::new("agent", "session");
        base.working_directory = dir.path().into();
        base.call_id = Some("call-with-output".into());
        let ctx = crate::tool_executor::GatewayToolContext::new(
            &base,
            tokio::sync::mpsc::unbounded_channel().0,
            gateway.state.storage.clone(),
        )
        .with_call_stop(stop);
        let mut stdout = Capture::sharing(4, "stdout.txt");
        let mut stderr = Capture::sharing(4, "stderr.txt");
        stdout.read(&ctx, b"progress".as_slice()).await.unwrap();
        stderr.read(&ctx, b"diagnostic".as_slice()).await.unwrap();
        let mut result = json!({});
        report_streams(&ctx, stdout, stderr, 4, &mut result).await;
        for key in ["stdout_artifact_path", "stderr_artifact_path"] {
            assert!(
                ctx.working_directory()
                    .join(result[key].as_str().unwrap())
                    .is_file()
            );
        }
        drop(owner);
        for key in ["stdout_artifact_path", "stderr_artifact_path"] {
            assert!(
                !ctx.working_directory()
                    .join(result[key].as_str().unwrap())
                    .exists()
            );
        }
    }
}
