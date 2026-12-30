//! The identifying parts of a post sent to a workflow worker. The request
//! record and the delivery use the same marks. A reply can cite a post id
//! without carrying that post's own heading or body.

use std::fmt::Display;

pub fn heading(id: impl Display, seq: u64) -> String {
    format!("post_id: {id}, seq {seq}")
}

pub fn marked_body(id: impl Display, body: &str) -> String {
    format!("<post {id}>\n{body}\n</post {id}>")
}
