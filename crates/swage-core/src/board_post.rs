//! The identifying parts of a post sent to a workflow worker. The request
//! record and the delivery use the same marks. A reply can cite a post id
//! without carrying that post's own heading or body.

use std::fmt::Display;

pub fn heading(id: impl Display, seq: u64) -> String {
    format!("post_id: {id}, seq {seq}")
}

fn marks(id: impl Display) -> (String, String) {
    (format!("<post {id}>\n"), format!("\n</post {id}>"))
}

pub fn marked_body(id: impl Display, body: &str) -> String {
    let (open, close) = marks(id);
    format!("{open}{body}{close}")
}

/// Only replay a beginning that was actually between the post's own marks.
pub fn shown_body(id: impl Display, text: &str) -> Option<&str> {
    let (open, close) = marks(id);
    let (_, after) = text.split_once(&open)?;
    after.split_once(&close).map(|(shown, _)| shown)
}
