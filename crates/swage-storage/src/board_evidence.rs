//! Whether something sent to a model carries a post of a workflow's board.
//! The store asks it of the requests a worker's model answered, and a running
//! turn of the messages it already holds, so that neither counts a post the
//! other would not.
//!
//! A post reaches a model in two forms:
//! - Swage's own delivery, which names each post in its heading and puts the
//!   post's words between marks. Text is split at the outermost marks, so a
//!   heading or marks quoted inside another post's words prove nothing.
//! - The result of a tool that read the board. Only its structured fields
//!   count: no text in a result is ever read as a delivery. A read too long
//!   for one answer comes in parts, which count once all of them are there.

use serde_json::Value;
use swage_core::board_post::{heading, scan_delivery, structured};

pub struct Post<'a> {
    pub run: &'a str,
    pub discussion: Option<&'a str>,
    pub id: &'a str,
    pub seq: u64,
    pub body: &'a str,
}

/// What of one post a model was sent.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Carried<'a> {
    pub whole: bool,
    /// The words a delivery of Swage's own gave for it: the post's, its
    /// beginning, what a step before the model put in their place, or none
    /// where it gave only their size. `None` where there was no delivery.
    pub delivered: Option<&'a str>,
}

impl Carried<'_> {
    pub fn is_any(&self) -> bool {
        self.whole || self.delivered.is_some()
    }
}

impl Post<'_> {
    pub fn carried<'v>(&self, sent: &'v Value) -> Carried<'v> {
        let mut carried = Carried::default();
        let mut parts = Parts::default();
        self.look(sent, &mut parts, &mut carried);
        carried
    }

    fn look<'v>(&self, value: &'v Value, parts: &mut Parts, carried: &mut Carried<'v>) {
        match value {
            Value::String(text) if self.is_named_in(text) => {
                if let Some(answer) = structured(text) {
                    carried.whole |= self.is_read_in(&answer);
                } else {
                    self.look_in_delivery(text, carried);
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.look(item, parts, carried);
                }
            }
            Value::Object(fields) => {
                let is_result = is_tool_result(value);
                for (name, item) in fields {
                    match name.as_str() {
                        "content" | "output" if is_result => {
                            carried.whole |= self.is_answered_by(item, parts);
                        }
                        "functionResponse" => {
                            for answer in item["response"].as_object().into_iter().flatten() {
                                carried.whole |= self.is_answered_by(answer.1, parts);
                            }
                        }
                        // What an installed program was handed, each marked
                        // with whether its model is known to have gone on
                        // from it.
                        "tool_results" => {
                            for result in item.as_array().into_iter().flatten() {
                                if result["read"] != false {
                                    carried.whole |= self.is_answered_by(&result["output"], parts);
                                }
                            }
                        }
                        _ => self.look(item, parts, carried),
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether a tool's answer gave the post, as text, as parts of a message
    /// or as it is.
    fn is_answered_by(&self, answer: &Value, parts: &mut Parts) -> bool {
        // Once it has, no part still to come can matter.
        let read = |answer: &Value, parts: &mut Parts| {
            self.is_read_in(answer) || parts.complete(answer, self)
        };
        match answer {
            Value::String(text) => {
                (self.is_named_in(text) || text.contains(PART))
                    && structured(text).is_some_and(|answer| read(&answer, parts))
            }
            Value::Array(items) => items.iter().any(|item| self.is_answered_by(item, parts)),
            Value::Object(_) => match (&answer["type"], &answer["text"]) {
                (Value::String(_), text @ Value::String(_)) => self.is_answered_by(text, parts),
                _ => read(answer, parts),
            },
            _ => false,
        }
    }

    fn is_named_in(&self, text: &str) -> bool {
        text.contains(self.id)
            && text.contains(self.run)
            && self
                .discussion
                .is_none_or(|discussion| text.contains(discussion))
    }

    /// Reading a board returns one post or a page of them, from one
    /// discussion or from the reader's private messages. A listing, an
    /// excerpt or a `reply_to` is no proof. Text inside a result is somebody's
    /// words and is not looked into.
    fn is_read_in(&self, result: &Value) -> bool {
        let is_this = |post: &Value| post["post_id"] == self.id && post["body"] == self.body;
        match result {
            Value::Object(fields) => {
                (result["run_id"] == self.run
                    && result["discussion_id"].as_str() == self.discussion
                    && (is_this(&result["post"])
                        || result["posts"]
                            .as_array()
                            .is_some_and(|posts| posts.iter().any(is_this))))
                    || fields.values().any(|field| self.is_read_in(field))
            }
            Value::Array(items) => items.iter().any(|item| self.is_read_in(item)),
            _ => false,
        }
    }

    fn look_in_delivery<'v>(&self, text: &'v str, carried: &mut Carried<'v>) {
        let (frame, bodies) = scan_delivery(text);
        if !frame.contains(&heading(self.id, self.seq)) {
            return;
        }
        let shown = bodies
            .into_iter()
            .find_map(|(id, body)| (id == self.id).then_some(body))
            .unwrap_or_default();
        carried.whole |= shown == self.body;
        if carried
            .delivered
            .is_none_or(|earlier| shown.len() > earlier.len())
        {
            carried.delivered = Some(shown);
        }
    }
}

/// Where an answer that holds part of a longer read keeps that part.
const PART: &str = "output";
/// The tool that reads a board.
const READER: &str = "workflow_inspect";

/// Long reads as they are put together again. Several can be under way, in
/// any order, and one given up halfway never becomes whole.
#[derive(Default)]
struct Parts(Vec<LongRead>);

/// What there is so far of one long text, cut in parts. Each part but the
/// last comes with the call that reads on, which names the text by its
/// arguments and by its place among the items read, and says how far the
/// reader has got in it.
struct LongRead {
    text: String,
    arguments: Value,
    item: u64,
}

/// The item that the call reading on goes on with, and where in it.
fn reads_on(follow_up: &Value) -> Option<(Value, u64, usize)> {
    let mut arguments = follow_up["arguments"].clone();
    let page = arguments.as_object_mut()?.remove("page")?;
    let (_, item, at): (String, u64, usize) =
        serde_json::from_str(page["cursor"].as_str()?).ok()?;
    Some((arguments, item, at))
}

impl Parts {
    /// Whether this answer completes a read of the post. Each part is JSON
    /// cut anywhere, between the lines Swage puts round delivered material,
    /// and is of the whole answer or of one post of a page.
    fn complete(&mut self, answer: &Value, post: &Post<'_>) -> bool {
        let Some(part) = answer[PART]
            .as_str()
            .and_then(|framed| framed.rsplit("\n\n").nth(1))
        else {
            return false;
        };
        let goes_on = &answer["follow_up"]["tool"];
        let is_last = goes_on.is_null()
            && (answer["run_id"] == post.run
                || answer.as_object().is_some_and(|a| {
                    a.keys()
                        .all(|key| matches!(key.as_str(), PART | "offset_bytes" | "total_bytes"))
                }));
        if goes_on != READER && !is_last {
            return false;
        }
        // The answer's own list says which item it is of, where it has one.
        let listed = answer["first_item"].as_u64();
        if let Some((arguments, item, at)) = reads_on(&answer["follow_up"])
            && listed.is_none_or(|listed| listed == item)
            && at > 0
        {
            if at == part.len() {
                self.0.push(LongRead {
                    text: part.to_owned(),
                    arguments,
                    item,
                });
            } else {
                for read in &mut self.0 {
                    if read.item == item
                        && read.arguments == arguments
                        && read.text.len() + part.len() == at
                    {
                        read.text.push_str(part);
                    }
                }
            }
            return false;
        }
        // The last part does not say what it is the end of. Joined to
        // another read, it gives words that are not this post's.
        let offset = answer["offset_bytes"].as_u64();
        self.0
            .iter()
            .filter(|read| listed.is_none_or(|listed| listed == read.item))
            .filter(|read| offset.is_none_or(|offset| offset == read.text.len() as u64))
            .any(|read| {
                let whole = format!("{}{part}", read.text);
                let Ok(read) = serde_json::from_str::<Value>(&whole) else {
                    return false;
                };
                let mut page = answer.clone();
                page["posts"] = Value::Array(vec![read.clone()]);
                post.is_read_in(&read) || post.is_read_in(&page)
            })
    }
}

/// Whether an object of a request is what a tool returned, in the form of
/// any provider Swage speaks to or in its own.
fn is_tool_result(value: &Value) -> bool {
    value["role"] == "tool"
        || matches!(
            value["type"].as_str(),
            Some("tool_result" | "function_call_output" | "custom_tool_call_output")
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use swage_core::board_post::marked_body;
    use uuid::Uuid;

    fn delivery(id: &str, seq: u64, body: &str) -> String {
        format!(
            "Run run-1, discussion talk-1\n{}\n{}",
            heading(id, seq),
            marked_body(id, body)
        )
    }

    /// The words of one post can quote another whole: its delivery, or the
    /// result of reading it. Whoever is sent only the quoting post has been
    /// sent the other by nobody.
    #[test]
    fn a_post_quoted_in_another_is_not_carried() {
        let (original, quoting) = (
            Uuid::from_u128(1).to_string(),
            Uuid::from_u128(2).to_string(),
        );
        let post = Post {
            run: "run-1",
            discussion: Some("talk-1"),
            id: &original,
            seq: 1,
            body: "Use wide margins.",
        };
        let read = |id: &str, body: &str| json!({"run_id":"run-1","discussion_id":"talk-1","post":{"post_id":id,"body":body}});
        let whole = Carried {
            whole: true,
            delivered: None,
        };
        for quoted in [
            delivery(&original, 1, post.body),
            read(&original, post.body).to_string(),
        ] {
            let result = read(&quoting, &quoted);
            for sent in [
                json!({"prompt":"Go on","tool_results":[{"call_id":"a","output":result}]}),
                json!({"messages":[{"role":"tool","content":result.to_string()}]}),
                json!({"messages":[{"role":"user","content":[{"type":"tool_result","content":result.to_string()}]}]}),
                json!({"contents":[{"role":"user","parts":[{"functionResponse":{"response":{"result":result.to_string()}}}]}]}),
                json!({"messages":[{"role":"user","content":delivery(&quoting, 2, &quoted)}]}),
            ] {
                assert!(!post.carried(&sent).is_any(), "{sent}");
            }
        }
        let result = read(&original, post.body);
        for sent in [
            json!({"tool_results":[{"call_id":"a","output":result}]}),
            json!({"input":[{"type":"function_call_output","output":result.to_string()}]}),
            json!({"contents":[{"parts":[{"functionResponse":{"response":{"result":result.to_string()}}}]}]}),
        ] {
            assert_eq!(post.carried(&sent), whole, "{sent}");
        }
    }

    /// One text read in three parts, each but the last with the call that
    /// reads on from it, as the tool that reads a board gives them.
    fn parts(written: &str, header: &Value, arguments: &Value, item: u64) -> [Value; 3] {
        let ends = [1, 2, 3].map(|n| written.ceil_char_boundary(written.len() * n / 3));
        let mut from = 0;
        ends.map(|end| {
            let mut answer = header.clone();
            answer["output"] = json!(format!("From outside:\n\n{}\n\nEnd.", &written[from..end]));
            answer["offset_bytes"] = json!(from);
            answer["total_bytes"] = json!(written.len());
            from = end;
            if end < written.len() {
                let mut arguments = arguments.clone();
                arguments["page"] = json!({"cursor": json!(["place", item, end]).to_string()});
                answer["follow_up"] = json!({"tool":"workflow_inspect","arguments":arguments});
            } else if answer["total_items"].as_u64().is_some_and(|n| item + 1 < n) {
                let mut arguments = arguments.clone();
                arguments["page"] = json!({"cursor": json!(["place", item + 1, 0]).to_string()});
                answer["follow_up"] = json!({"tool":"workflow_inspect","arguments":arguments});
            }
            answer
        })
    }

    /// The same answers as a provider is sent them and as an installed
    /// program is handed them.
    fn sent(answers: &[&Value]) -> [Value; 2] {
        let messages: Vec<_> = answers
            .iter()
            .map(|answer| json!({"role":"tool","content":answer.to_string()}))
            .collect();
        let results: Vec<_> = answers
            .iter()
            .map(|answer| json!({"output":answer}))
            .collect();
        [
            json!({"messages": messages}),
            json!({"tool_results": results}),
        ]
    }

    /// A long read is answered in parts, and has given the post once all of
    /// them are there.
    #[test]
    fn a_post_read_in_parts_is_carried_by_the_last() {
        let id = Uuid::from_u128(1).to_string();
        let body = "Use “wide” margins.\n\n".repeat(20);
        let post = Post {
            run: "run-1",
            discussion: Some("talk-1"),
            id: &id,
            seq: 1,
            body: &body,
        };
        let row = json!({"post_id":id,"body":body});
        let whole = json!({"run_id":"run-1","discussion_id":"talk-1","post":row});
        let page = json!({
            "run_id":"run-1","discussion_id":"talk-1","first_item":1,"total_items":3
        });
        for (written, header) in [(row.to_string(), page), (whole.to_string(), json!({}))] {
            let asked = json!({"view":"discussions","discussion_id":"talk-1"});
            let [first, second, last] = parts(&written, &header, &asked, 1);
            // One given up after its first part changes nothing.
            for sent in sent(&[&first, &first, &second, &last]) {
                assert!(post.carried(&sent).whole, "{sent}");
            }
            for some in [[&first, &second], [&first, &last], [&second, &last]] {
                for sent in sent(&some) {
                    assert!(!post.carried(&sent).is_any(), "{sent}");
                }
            }
        }
    }

    /// Two long posts read side by side have both been read, whether each
    /// was asked for by itself or both are on one page. Until its own last
    /// part is there, neither has.
    #[test]
    fn two_long_posts_read_in_alternating_parts_are_both_carried() {
        let ids = [1, 2].map(|n| Uuid::from_u128(n).to_string());
        // Of one length, so that the place in the text tells them apart
        // no better than it has to.
        let bodies = ["Use wide margins. ", "Try indigo ink... "].map(|body| body.repeat(40));
        let posts = [0, 1].map(|n| Post {
            run: "run-1",
            discussion: Some("talk-1"),
            id: &ids[n],
            seq: n as u64 + 1,
            body: &bodies[n],
        });
        let alone = [0, 1].map(|n| {
            let whole = json!({
                "run_id":"run-1","discussion_id":"talk-1",
                "post":{"post_id":ids[n],"body":bodies[n]}
            });
            let asked = json!({"view":"discussions","post_id":ids[n]});
            parts(&whole.to_string(), &json!({}), &asked, 0)
        });
        let on_one_page = [0, 1].map(|n| {
            let row = json!({"post_id":ids[n],"body":bodies[n]}).to_string();
            let header = json!({
                "run_id":"run-1","discussion_id":"talk-1","first_item":n,"total_items":2
            });
            let asked = json!({"view":"discussions","discussion_id":"talk-1"});
            parts(&row, &header, &asked, n as u64)
        });
        for [one, other] in [alone, on_one_page] {
            let so_far = [&one[0], &other[0], &one[1], &other[1], &one[2], &other[2]];
            for sent in sent(&so_far) {
                assert!(posts.iter().all(|post| post.carried(&sent).whole), "{sent}");
            }
            for sent in sent(&so_far[..5]) {
                assert!(posts[0].carried(&sent).whole, "{sent}");
                assert!(!posts[1].carried(&sent).is_any(), "{sent}");
            }
        }
    }

    /// The person's yes is told on lines above a result, and changes nothing
    /// about what was read.
    #[test]
    fn a_read_the_person_allowed_is_carried() {
        let id = Uuid::from_u128(1).to_string();
        let post = Post {
            run: "run-1",
            discussion: None,
            id: &id,
            seq: 1,
            body: "Use wide margins.",
        };
        let result = json!({"run_id":"run-1","posts":[{"post_id":id,"body":post.body}]});
        let noted = format!(
            "[The user approved this tool call once; it ran after approval.]\n[Checked.]\n{result}"
        );
        for sent in [
            json!({"messages":[{"role":"tool","content":noted}]}),
            json!({"tool_results":[{"output":noted}]}),
        ] {
            assert!(post.carried(&sent).whole, "{sent}");
        }
    }
}
