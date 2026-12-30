//! What a tool's output says of the places its text was cut.
//!
//! The process that runs a tool may be a sandbox or a paired machine, which
//! are never given the stored secrets, so it cannot tell a cut that falls
//! inside one. It reports what stood around each cut, and the gateway moves
//! the cuts and takes the report out of the output.

use std::ops::Range;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The field of [`TextAroundCuts`] in a tool's output.
pub const TEXT_AROUND_CUTS: &str = "text_around_cuts";

/// What the output of a tool that returns text in part holds beside its own
/// fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
pub struct TextAroundCuts {
    pub text_around_cuts: Vec<TextCut>,
}

/// One text cut from a longer one. Places are byte offsets in the `output`
/// field beside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum TextCut {
    /// The beginning of a text, or all of one that was broken off. A
    /// `follow_up` that carries on from its end does so from the start of a
    /// value the end was inside.
    Leading {
        /// Source bytes per U+FFFD in the output, omitted for valid UTF-8.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(optional, as = "Option<_>")]
        replacement_widths: Vec<u8>,
    },
    /// A page from anywhere in a text. A value its edges are inside is part
    /// of it as the marker, and the next page begins behind that value.
    Page {
        /// For a shell read, where the page ends in output, before any
        /// newline and labelled stderr appended by the shell.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout_bytes: Option<usize>,
        before: String,
        after: String,
        /// Whether the text goes on behind `after`.
        goes_on: bool,
        /// Source bytes per U+FFFD in the page followed by `after`, omitted for valid UTF-8.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(optional, as = "Option<_>")]
        replacement_widths: Vec<u8>,
    },
    /// One of a command's streams.
    Stream {
        shown: Range<usize>,
        /// Whether the stream was broken off where it ends here.
        broken_off: bool,
        middle: Option<LeftOutMiddle>,
    },
}

/// The middle of a stream, with a note in its place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
pub struct LeftOutMiddle {
    pub stream: String,
    pub note: Range<usize>,
    /// The end of what was left out.
    pub before_rest: String,
    /// Source bytes per U+FFFD in the two shown parts, omitted for valid UTF-8.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub replacement_widths: Vec<u8>,
    pub bytes: usize,
    pub of: usize,
}
