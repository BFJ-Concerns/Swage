//! Keeping stored secrets out of the edges of text a tool returns in part.
//!
//! Masking finds a value where the whole of it is, so a value that a cut
//! falls inside has to be dealt with at the cut. The tool that cuts cannot do
//! it: it may run in a sandbox or on a paired machine, neither of which is
//! ever given the values. So it says in the result what stood around each cut
//! ([`note_cut`]), and the gateway, which has the values, moves the cuts
//! clear of them and takes the note out ([`settle`]) before anything else
//! reads the result.

use std::ops::Range;

use super::program_output::label_streams;
use serde_json::{Value, json};
use swage_core::secret_masking::{REDACTED_SECRET, value_across};
use swage_protocol::text_cuts::TEXT_AROUND_CUTS;
pub(super) use swage_protocol::text_cuts::{LeftOutMiddle, TextCut};

/// How many bytes to each side of a cut are kept to find a value in. A value
/// written out longer than this is not found from where its text breaks off
/// behind a cut.
pub(crate) const AROUND: usize = 16 * 1024;

/// What stands where the middle of a stream was left out.
pub(super) fn left_out_note(stream: &str, bytes: usize, of: usize) -> String {
    format!("\n[{stream} cut here: {bytes} of {of} bytes left out]\n")
}

/// The gateway sees only the lossy strings. Record the original width
/// of each replacement character, including literal ones, in display order.
pub(super) fn replacement_widths(parts: &[&[u8]]) -> Vec<u8> {
    let mut widths = Vec::new();
    for part in parts {
        for chunk in part.utf8_chunks() {
            widths.extend(
                chunk
                    .valid()
                    .matches(char::REPLACEMENT_CHARACTER)
                    .map(|_| 3),
            );
            if !chunk.invalid().is_empty() {
                widths.push(chunk.invalid().len() as u8);
            }
        }
    }
    if widths.iter().all(|width| *width == 3) {
        return Vec::new();
    }
    widths
}

/// The bytes in the saved file represented by a range of the decoded text.
fn source_bytes(text: &str, range: Range<usize>, widths: &[u8]) -> usize {
    if widths.is_empty() || range.is_empty() {
        return range.len();
    }
    let replacements = |s: &str| s.matches(char::REPLACEMENT_CHARACTER).count();
    let extra = widths
        .iter()
        .skip(replacements(&text[..range.start]))
        .take(replacements(&text[range.clone()]))
        .map(|width| 3usize.saturating_sub(usize::from(*width)))
        .sum::<usize>();
    range.len() - extra
}

/// Say in `result` that its `output` was cut so. No result leaves the
/// gateway's tool execution with this in it.
pub(super) fn note_cut(result: &mut Value, cut: TextCut) {
    match &mut result[TEXT_AROUND_CUTS] {
        Value::Array(cuts) => cuts.push(json!(cut)),
        none => *none = json!([cut]),
    }
}

/// Move the cuts a tool made in `result` clear of `values`, and take out what
/// it said of them.
pub(crate) fn settle(result: &mut Value, values: &[String]) {
    let Some(cuts) = result
        .as_object_mut()
        .and_then(|it| it.remove(TEXT_AROUND_CUTS))
    else {
        return;
    };
    if values.is_empty() {
        return;
    }
    // Written by this program, if by another process of it.
    let Ok(cuts) = serde_json::from_value::<Vec<TextCut>>(cuts) else {
        return withhold(result);
    };
    let Some(mut output) = result["output"].as_str().map(str::to_owned) else {
        return;
    };
    // The last first, which leaves the places of those before it.
    for cut in cuts.into_iter().rev() {
        let settled = match cut {
            TextCut::Leading { replacement_widths } => {
                let end = clear_end(&output, values);
                move_follow_up(result, &output, output.len(), end, &replacement_widths);
                output.truncate(end);
                Some(())
            }
            TextCut::Page {
                stdout_bytes,
                before,
                after,
                goes_on,
                replacement_widths,
            } => {
                let end = stdout_bytes.unwrap_or(output.len());
                let Some((page, suffix)) = output.split_at_checked(end) else {
                    return withhold(result);
                };
                let mut settled = settled_page(
                    result,
                    &before,
                    page,
                    &after,
                    goes_on,
                    values,
                    &replacement_widths,
                );
                if stdout_bytes.is_some() {
                    let ends = settled.len();
                    // Rejoin after moving the edge. An inserted newline was
                    // never part of the file.
                    settled.push_str(suffix.strip_prefix('\n').unwrap_or(suffix));
                    label_streams(result, &mut settled, ends);
                }
                output = settled;
                Some(())
            }
            TextCut::Stream {
                shown,
                broken_off,
                middle,
            } => {
                let is_stdout = shown.start == 0;
                settle_stream(result, &mut output, shown, broken_off, middle, values).map(|ends| {
                    if is_stdout {
                        label_streams(result, &mut output, ends);
                    }
                })
            }
        };
        if settled.is_none() {
            return withhold(result);
        }
    }
    result["output"] = json!(output);
}

/// The places a result gives are not in its text, so nothing can be said of
/// its edges.
fn withhold(result: &mut Value) {
    result["output"] = json!(REDACTED_SECRET);
}

/// Where `text`, which goes on, can end without ending inside a value.
fn clear_end(text: &str, values: &[String]) -> usize {
    value_across(text, text.len(), true, values).map_or(text.len(), |value| value.start)
}

/// The page with neither edge inside a value, and `result`'s way to the next
/// page moved to match.
fn settled_page(
    result: &mut Value,
    before: &str,
    page: &str,
    after: &str,
    goes_on: bool,
    values: &[String],
    widths: &[u8],
) -> String {
    let text = [before, page, after].concat();
    let (start, end) = (before.len(), before.len() + page.len());
    let first = value_across(&text, start, goes_on, values).map(|value| value.end);
    let last = value_across(&text, end, goes_on, values);
    let from = first.unwrap_or(start);
    let move_to = |result: &mut Value, to| {
        move_follow_up(result, &text[start..], page.len(), to - start, widths);
    };
    let mut settled = String::new();
    if first.is_some() {
        settled.push_str(REDACTED_SECRET);
    }
    if from >= end {
        move_to(result, from);
        return settled;
    }
    let Some(last) = last else {
        settled.push_str(&text[from..end]);
        return settled;
    };
    settled.push_str(&text[from..last.start]);
    if last.start > from && result["follow_up"].is_object() {
        // The next page has all of it.
        move_to(result, last.start);
    } else {
        settled.push_str(REDACTED_SECRET);
        move_to(result, last.end);
    }
    settled
}

/// Move the continuation by the source bytes and lines crossed by the
/// cut. A continuation with nothing left to give goes.
fn move_follow_up(result: &mut Value, text: &str, old: usize, new: usize, widths: &[u8]) {
    let arguments = &result["follow_up"]["arguments"];
    let Some(offset) = arguments["offset_bytes"].as_u64() else {
        return;
    };
    let crossed = old.min(new)..old.max(new);
    let lines = text[crossed.clone()].matches('\n').count() as u64;
    let bytes = source_bytes(text, crossed, widths) as u64;
    let left = arguments["line_count"].as_u64().map(|left| {
        if new < old {
            left + lines
        } else {
            left.saturating_sub(lines)
        }
    });
    let offset = if new < old {
        offset.saturating_sub(bytes)
    } else {
        offset + bytes
    };
    if left == Some(0) || result["total_bytes"].as_u64() == Some(offset) {
        let fields = result.as_object_mut().expect("a result with fields");
        for field in ["follow_up", "next_offset_bytes", "truncated"] {
            fields.remove(field);
        }
        return;
    }
    let arguments = &mut result["follow_up"]["arguments"];
    arguments["offset_bytes"] = json!(offset);
    if let Some(left) = left {
        arguments["line_count"] = json!(left);
    }
    if !result["next_offset_bytes"].is_null() {
        result["next_offset_bytes"] = json!(offset);
    }
}

/// Answers where the stream now ends.
fn settle_stream(
    result: &mut Value,
    output: &mut String,
    shown: Range<usize>,
    broken_off: bool,
    middle: Option<LeftOutMiddle>,
    values: &[String],
) -> Option<usize> {
    let Range { start, end } = shown;
    let mut from = start;
    if let Some(middle) = &middle {
        // With what was left out before it, since a value that began there
        // can go on to the end, whole or broken off.
        let rest = output.get(middle.note.end..end)?;
        let text = [&middle.before_rest, rest].concat();
        let at = middle.before_rest.len();
        let inside = value_across(&text, at, broken_off, values);
        from = middle.note.end + inside.map_or(0, |value| value.end - at);
    }
    let ends = if broken_off {
        from + clear_end(output.get(from..end)?, values)
    } else {
        end
    };
    let Some(middle) = middle else {
        output.replace_range(ends..end, "");
        return Some(ends);
    };
    let head = output.get(start..middle.note.start)?;
    let kept = clear_end(head, values);
    let widths = &middle.replacement_widths;
    let removed = source_bytes(head, kept..head.len(), widths);
    if removed > 0
        && let Some(next) = result.get_mut(format!("{}_follow_up", middle.stream))
        && let Some(offset) = next["arguments"]["offset_bytes"].as_u64()
    {
        next["arguments"]["offset_bytes"] = json!(offset.saturating_sub(removed as u64));
    }
    let stream = output.get(start..end)?;
    let dropped = removed
        + source_bytes(stream, middle.note.end - start..from - start, widths)
        + source_bytes(stream, ends - start..end - start, widths);
    output.replace_range(ends..end, "");
    let note = left_out_note(&middle.stream, middle.bytes + dropped, middle.of);
    output.replace_range(start + kept..from, &note);
    Some(start + kept + note.len() + (ends - from))
}

#[cfg(test)]
mod tests;
