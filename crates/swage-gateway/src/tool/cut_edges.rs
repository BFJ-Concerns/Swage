//! Keeping stored secrets out of the edges of text a tool returns in part.
//!
//! Masking finds a value where the whole of it is, so a value that a cut
//! falls inside has to be dealt with at the cut. The tool that cuts cannot do
//! it: it may run in a sandbox or on a paired machine, neither of which is
//! ever given the values. So it says in the result what stood around each cut
//! ([`Cut::note_in`]), and the gateway, which has the values, moves the cuts
//! clear of them and takes the note out ([`settle`]) before anything else
//! reads the result.

use std::ops::Range;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use swage_core::secret_masking::{REDACTED_SECRET, value_across};

/// The field of a result that says what stood around its cuts. No result
/// leaves the gateway's tool execution with it.
const FIELD: &str = "text_around_cuts";

/// How many bytes to each side of a cut are kept to find a value in. A value
/// written out longer than this is not found from where its text breaks off
/// behind a cut.
pub(crate) const AROUND: usize = 16 * 1024;

/// One text cut from a longer one. Places are byte offsets in the result's
/// `output`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Cut {
    /// The beginning of a text, or all of one that was broken off. A
    /// `follow_up` that carries on from its end does so from the start of a
    /// value the end was inside.
    Leading,
    /// A page from anywhere in a text. A value its edges are inside is part
    /// of it as the marker, and the next page begins behind that value.
    Page {
        before: String,
        after: String,
        /// Whether the text goes on behind `after`.
        goes_on: bool,
    },
    /// One of a command's streams.
    Stream(StreamCut),
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct StreamCut {
    pub(super) shown: Range<usize>,
    /// Whether the stream was broken off where it ends here.
    pub(super) broken_off: bool,
    pub(super) middle: Option<LeftOut>,
}

/// The middle of a stream, with [`left_out_note`] in its place.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct LeftOut {
    pub(super) stream: String,
    pub(super) note: Range<usize>,
    /// The end of what was left out.
    pub(super) before_rest: String,
    pub(super) bytes: usize,
    pub(super) of: usize,
}

/// What stands where the middle of a stream was left out.
pub(super) fn left_out_note(stream: &str, bytes: usize, of: usize) -> String {
    format!("\n[{stream} cut here: {bytes} of {of} bytes left out]\n")
}

impl Cut {
    /// Say in `result` that its `output` was cut so.
    pub(super) fn note_in(self, result: &mut Value) {
        match &mut result[FIELD] {
            Value::Array(cuts) => cuts.push(json!(self)),
            none => *none = json!([self]),
        }
    }
}

/// Move the cuts a tool made in `result` clear of `values`, and take out what
/// it said of them.
pub(crate) fn settle(result: &mut Value, values: &[String]) {
    let Some(cuts) = result.as_object_mut().and_then(|it| it.remove(FIELD)) else {
        return;
    };
    if values.is_empty() {
        return;
    }
    // Written by this program, if by another process of it.
    let Ok(cuts) = serde_json::from_value::<Vec<Cut>>(cuts) else {
        return withhold(result);
    };
    let Some(mut output) = result["output"].as_str().map(str::to_owned) else {
        return;
    };
    // The last first, which leaves the places of those before it.
    for cut in cuts.into_iter().rev() {
        let settled = match cut {
            Cut::Leading => {
                let end = clear_end(&output, values);
                move_follow_up(result, &output[end..], "");
                output.truncate(end);
                Some(())
            }
            Cut::Page {
                before,
                after,
                goes_on,
            } => {
                output = settled_page(result, &before, &output, &after, goes_on, values);
                Some(())
            }
            Cut::Stream(stream) => settle_stream(&mut output, stream, values),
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
) -> String {
    let text = [before, page, after].concat();
    let (start, end) = (before.len(), before.len() + page.len());
    let first = value_across(&text, start, goes_on, values).map(|value| value.end);
    let last = value_across(&text, end, goes_on, values);
    let from = first.unwrap_or(start);
    let mut settled = String::new();
    if first.is_some() {
        settled.push_str(REDACTED_SECRET);
    }
    if from >= end {
        move_follow_up(result, "", &text[end..from]);
        return settled;
    }
    let Some(last) = last else {
        settled.push_str(&text[from..end]);
        return settled;
    };
    settled.push_str(&text[from..last.start]);
    if last.start > from && result["follow_up"].is_object() {
        // The next page has all of it.
        move_follow_up(result, &text[last.start..end], "");
    } else {
        settled.push_str(REDACTED_SECRET);
        move_follow_up(result, "", &text[end..last.end]);
    }
    settled
}

/// Have the `follow_up` in `result` carry on `earlier` or `later` than the
/// end of the text it was made for, by the length of either. One with
/// nothing left to give goes.
fn move_follow_up(result: &mut Value, earlier: &str, later: &str) {
    let lines = |text: &str| text.matches('\n').count() as u64;
    let arguments = &result["follow_up"]["arguments"];
    let Some(offset) = arguments["offset_bytes"].as_u64() else {
        return;
    };
    let offset = offset + later.len() as u64 - earlier.len() as u64;
    let left = arguments["line_count"]
        .as_u64()
        .map(|left| (left + lines(earlier)).saturating_sub(lines(later)));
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

fn settle_stream(output: &mut String, cut: StreamCut, values: &[String]) -> Option<()> {
    let Range { start, end } = cut.shown;
    let mut from = start;
    if let Some(middle) = &cut.middle {
        // With what was left out before it, since a value that began there
        // can go on to the end, whole or broken off.
        let rest = output.get(middle.note.end..end)?;
        let text = [&middle.before_rest, rest].concat();
        let at = middle.before_rest.len();
        let inside = value_across(&text, at, cut.broken_off, values);
        from = middle.note.end + inside.map_or(0, |value| value.end - at);
    }
    if cut.broken_off {
        let kept = clear_end(output.get(from..end)?, values);
        output.replace_range(from + kept..end, "");
    }
    let Some(middle) = cut.middle else {
        return Some(());
    };
    let head = output.get(start..middle.note.start)?;
    let kept = clear_end(head, values);
    let dropped = head.len() - kept + from - middle.note.end;
    output.replace_range(
        start + kept..from,
        &left_out_note(&middle.stream, middle.bytes + dropped, middle.of),
    );
    Some(())
}

#[cfg(test)]
mod tests;
