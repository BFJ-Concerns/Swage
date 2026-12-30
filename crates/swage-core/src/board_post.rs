//! The identifying parts of a post sent to a workflow worker. The request
//! record and the delivery use the same marks. A reply can cite a post id
//! without carrying that post's own heading or body.

use std::fmt::Display;
use uuid::Uuid;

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

/// Split delivery text into frame text outside top-level `<post id>` blocks
/// and the `(id, body)` pairs of those blocks. Because an author cannot know
/// a post's id while writing, nothing inside a post's body can close its own
/// block or forge another post's heading or marks at the top level.
pub fn scan_delivery(text: &str) -> (String, Vec<(&str, &str)>) {
    const OPEN: &str = "<post ";
    let mut frame = String::with_capacity(text.len());
    let mut bodies = Vec::new();
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(OPEN) {
        let open_start = pos + rel;
        let id_start = open_start + OPEN.len();
        if let Some(gt) = text[id_start..].find(">\n") {
            let id_end = id_start + gt;
            let id = &text[id_start..id_end];
            if Uuid::try_parse(id).is_ok() {
                let body_start = id_end + 2;
                let close = format!("\n</post {id}>");
                if let Some(close_rel) = text[body_start..].find(&close) {
                    let body_end = body_start + close_rel;
                    frame.push_str(&text[pos..open_start]);
                    bodies.push((id, &text[body_start..body_end]));
                    pos = body_end + close.len();
                    continue;
                }
            }
        }
        frame.push_str(&text[pos..id_start]);
        pos = id_start;
    }
    frame.push_str(&text[pos..]);
    (frame, bodies)
}

/// Only replay a beginning that was actually between the post's own top-level marks.
pub fn shown_body<'a>(id: impl Display, text: &'a str) -> Option<&'a str> {
    let wanted = id.to_string();
    let (_, bodies) = scan_delivery(text);
    bodies
        .into_iter()
        .find_map(|(found, body)| (found == wanted).then_some(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_heading_and_marks_inside_another_post_stay_out_of_frame() {
        let orig = Uuid::from_u128(1);
        let reply = Uuid::from_u128(2);
        let quoted = format!(
            "Seeing {}\n{}",
            heading(orig, 1),
            marked_body(orig, "Original text")
        );
        let delivery = format!(
            "Header\n{}\n{}\nFooter",
            heading(reply, 2),
            marked_body(reply, &quoted)
        );
        let (frame, bodies) = scan_delivery(&delivery);
        assert!(frame.contains(&heading(reply, 2)));
        assert!(!frame.contains(&heading(orig, 1)));
        assert_eq!(bodies, vec![(reply.to_string().as_str(), quoted.as_str())]);
        assert_eq!(shown_body(orig, &delivery), None);
        assert_eq!(shown_body(reply, &delivery), Some(quoted.as_str()));
    }
}
