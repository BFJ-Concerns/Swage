//! Select from the route's masked transcript. Message ids name branch
//! copies unambiguously. A call's number on that message survives providers
//! reusing a call id in later rounds.

use serde_json::{Map, json};
use swage_core::DeliveredMaterialFrame;
use swage_tool::operation::invalid;

use super::{Answer, Call, Receipt, ToolError, Value, View, async_trait};
use crate::{
    handlers::conversations::ThreadWindow,
    service::{ConversationService, DeliveredMessages, SearchHits},
    tool::record_read::{self, Read},
};

pub(super) struct Thread;
pub(super) struct Search;
pub(super) struct Turn;

async fn request(
    answer: &Answer<'_>,
    call: &Call,
    view: Option<&Value>,
) -> Result<Read, ToolError> {
    let mut args = json!({"operation":call.operation});
    if !call.path.is_empty() {
        args["path"] = json!(call.path);
    }
    if !call.query.is_empty() {
        args["query"] = json!(call.query);
    }
    if let Some(view) = view {
        args["view"] = view.clone();
    }
    Read::new(answer.caller.tool, args, "view", answer.context).await
}

fn open(thread: &Value) -> Value {
    json!({"tool":"conversation","arguments":{"operation":"get_thread","path":{"id":thread}}})
}

#[async_trait]
impl Receipt for Thread {
    async fn changed(&self, answer: Answer<'_>) -> Value {
        let thread = &answer.value["id"];
        json!({"id":thread,"state":answer.value["state"],"session_id":answer.value["session_id"],
            "follow_up":open(thread)})
    }
}

#[async_trait]
impl View for Turn {
    fn schema(&self) -> Value {
        record_read::schema()
    }

    async fn read(
        &self,
        answer: Answer<'_>,
        call: &Call,
        view: Option<&Value>,
    ) -> Result<Value, ToolError> {
        let read = request(&answer, call, view).await?;
        let state = answer.value["state"].clone();
        let mut page = read.page(answer.value, None, "")?;
        if page.get("output").is_some() {
            page["turn_id"] = call.path["id"].clone();
            page["state"] = state;
        }
        Ok(page)
    }
}

#[async_trait]
impl View for Search {
    fn schema(&self) -> Value {
        record_read::schema()
    }

    async fn read(
        &self,
        answer: Answer<'_>,
        call: &Call,
        view: Option<&Value>,
    ) -> Result<Value, ToolError> {
        let read = request(&answer, call, view).await?;
        let mut value = answer.value;
        let text = &read.arguments()["query"]["text"];
        let sources = answer
            .provenance
            .get::<SearchHits>()
            .ok_or_else(|| invalid(answer.caller.tool))?;
        for (index, hit) in value["matches"]
            .as_array_mut()
            .expect("search response")
            .iter_mut()
            .enumerate()
        {
            let source = &sources.0[index];
            let mut next = open(&hit["thread_id"]);
            if let Some(id) = hit.get("call_id") {
                next["arguments"]["view"] = json!({"call":source.number});
                next["arguments"]["query"] =
                    json!({"around_message_id":hit["message_id"],"around_call_id":id,"text":text});
            } else {
                next["arguments"]["view"] = json!({"message_id":hit["message_id"],"find":text});
            }
            if source.delivered || hit["speaker"] == "tool" {
                wrap(&read.frame, &mut hit["excerpt"]);
            }
            hit["open"] = next;
        }
        let mut page = read.page(value, Some("matches"), "")?;
        // The service cursor advances past the entire batch. Only expose
        // it with the final fragment of that batch.
        if page["truncated"] == true {
            page.as_object_mut()
                .expect("search page")
                .remove("next_cursor");
        }
        Ok(page)
    }
}

fn wrap(frame: &DeliveredMaterialFrame, value: &mut Value) {
    if !value.is_null() {
        let text = match value.take() {
            Value::String(s) => s,
            other => other.to_string(),
        };
        *value = Value::String(frame.wrap(&text));
    }
}

#[async_trait]
impl View for Thread {
    fn schema(&self) -> Value {
        let mut schema = record_read::schema();
        let fields = &mut schema["properties"];
        fields["detail"] = json!({"enum":["outline","speech","message","queued"],
            "description":"`outline`: a short row for each message. `speech`: the messages \
                whole, as sending one again needs, with their calls only counted. \
                `queued`, sent alone: the messages waiting to be sent."});
        fields["message_id"] = json!({"type":"string","format":"uuid",
            "description":"A message's `id`: reads that message whole, with its calls listed \
                by `number`. With `detail` `outline` or `speech`: the messages from that \
                one on."});
        fields["call"] = json!({"type":"integer","minimum":1,
            "description":"With `message_id`: one of that message's calls by its `number`, \
                with its arguments and result. The `number` tells calls apart, since a \
                `call_id` can repeat."});
        fields["find"] = json!({"type":"string","minLength":1,"maxLength":512,
            "description":"Text to look for, as one exact phrase, ignoring case. Alone: \
                lists where the thread read holds it, in messages and in call results, \
                each with `open`, the call that reads it there. With `message_id`, and \
                `call` for a result: reads that one from the match."});
        schema
    }

    async fn read(
        &self,
        answer: Answer<'_>,
        call: &Call,
        view: Option<&Value>,
    ) -> Result<Value, ToolError> {
        let read = request(&answer, call, view).await?;
        let view = view.unwrap_or(&Value::Null);
        let own = own_thread(&answer).await?;
        let mut value = answer.value;
        let bad = || invalid(answer.caller.tool);
        let window = answer.provenance.get::<ThreadWindow>();
        let focused =
            call.query.contains_key("around_call_id") && !call.query["around_call_id"].is_null();
        let around = call.query.get("around_message_id").filter(|v| !v.is_null());
        let selected = view.get("message_id");
        let one = selected.or(around);
        let number = view.get("call").and_then(Value::as_u64);
        let find = view["find"].as_str();
        let detail = view["detail"].as_str().unwrap_or(
            if selected.is_some() || number.is_some() || focused {
                "message"
            } else if around.is_some() {
                "speech"
            } else {
                "outline"
            },
        );
        if (selected.is_some() && around.is_some())
            || (detail == "message" && one.is_none())
            || (detail != "message" && (focused || number.is_some() || find.is_some()))
            || (detail == "queued" && one.is_some())
            || (find.is_some() && (number.is_some() || focused))
        {
            return Err(bad());
        }
        // A socket opening a view does not move a message.
        if let Some(fields) = value.as_object_mut() {
            fields.remove("arriving");
            fields.remove("view");
        }
        // Every read is itself a new call on the current turn. Its growing
        // account must not move a reader paging through earlier messages.
        // Keep message identities and text, and inspect the current account
        // only when explicitly selected.
        if own && let Some(turn_id) = answer.caller.turn_id {
            let turn = json!(turn_id);
            for message in value["messages"].as_array_mut().ok_or_else(bad)? {
                if message["turn_id"] == turn
                    && !(detail == "message" && one == Some(&message["id"]))
                {
                    message["parts"] = json!([]);
                    message["current_turn_calls_omitted"] = json!(true);
                }
            }
        }
        let source = swage_core::replay_digest(&value.to_string());
        let mut messages = value["messages"].take();
        let messages = messages.as_array_mut().expect("thread");
        let total = window.map_or(messages.len(), |w| w.total);
        value["message_count"] = json!(total);
        value["queued_count"] = json!(value["queued"].as_array().map_or(0, Vec::len));
        if let Some(w) = window {
            value["first_message"] = json!(w.first);
            value["last_message_id"] = json!(w.last_id);
        }
        let header = value.as_object_mut().expect("thread detail");

        if detail == "queued" {
            header.remove("messages");
            let waiting = header.entry("queued").or_insert_with(|| json!([]));
            for queued in waiting.as_array_mut().ok_or_else(bad)? {
                if queued["origin"] != "user" {
                    wrap(&read.frame, &mut queued["content"]);
                }
            }
            return read.page(value, Some("queued"), &source);
        }
        header.remove("queued");
        if let Some(id) = one.filter(|_| detail == "message" || selected.is_some()) {
            let at = messages
                .iter()
                .position(|m| m["id"] == *id)
                .ok_or_else(bad)?;
            value["first_message"] = json!(window.map_or(0, |w| w.first) + at);
            messages.drain(..at);
            if detail == "message" {
                messages.truncate(1);
            }
        }
        if own && detail == "outline" {
            value["own_conversation"] = json!(true);
        }
        value["detail"] = json!(detail);
        let delivered = answer
            .provenance
            .get::<DeliveredMessages>()
            .ok_or_else(bad)?;
        let selection = Selection {
            delivered,
            detail,
            own,
            number,
            find,
            window,
            focused,
            frame: &read.frame,
        };
        for message in messages.iter_mut() {
            selection.project(message).ok_or_else(bad)?;
        }
        value["messages"] = Value::Array(std::mem::take(messages));
        read.page(value, Some("messages"), &source)
    }
}

async fn own_thread(answer: &Answer<'_>) -> Result<bool, ToolError> {
    let value = &answer.value;
    let caller = answer.caller;
    if value["session_id"] != json!(caller.session_id) && value["id"] != json!(caller.session_id) {
        return Ok(false);
    }
    let Some(id) = caller.turn_id else {
        return Ok(true);
    };
    let state = crate::tool::require_gateway_state(
        answer.context,
        caller.tool,
        "This tool needs a gateway session.",
    )?;
    let turn = state
        .storage
        .get_turn(id)
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: caller.tool.to_owned(),
            message: error.to_string(),
        })?;
    let thread = value.get("root_thread_id").unwrap_or(&value["id"]);
    Ok(turn.is_none_or(|t| *thread == json!(t.thread_id)))
}

struct Selection<'a> {
    detail: &'a str,
    own: bool,
    number: Option<u64>,
    find: Option<&'a str>,
    window: Option<&'a ThreadWindow>,
    focused: bool,
    frame: &'a DeliveredMaterialFrame,
    delivered: &'a DeliveredMessages,
}

type Row = Map<String, Value>;

impl Selection<'_> {
    fn project(&self, message: &mut Value) -> Option<()> {
        let row = message.as_object_mut()?;
        let Value::Array(parts) = row.remove("parts")? else {
            return None;
        };
        let count = parts.iter().filter(|p| p.get("call").is_some()).count();
        row.retain(|_, v| !v.is_null());
        if !row.contains_key("current_turn_calls_omitted") {
            row.insert("call_count".into(), json!(count));
        }
        if count > 0 && !self.focused && self.number.is_none() {
            row.insert("call_results_omitted".into(), json!(true));
        }
        match self.detail {
            "outline" => self.outline(row, &parts),
            "speech" => (),
            "message" => {
                if let Some(query) = self.find {
                    Self::passage(row, query)?;
                } else if self.focused || self.number.is_some() {
                    self.calls(row, parts)?;
                } else {
                    row.insert("parts".into(), call_index(parts));
                }
            }
            _ => return None,
        }
        let id = message["id"].as_str()?.parse().ok()?;
        if self.delivered.contains(id) || message["origin"] == "tool" {
            for key in ["content", "submitted_content"] {
                if let Some(text) = message.get_mut(key) {
                    wrap(self.frame, text);
                }
            }
        }
        Some(())
    }

    fn outline(&self, row: &mut Row, parts: &[Value]) {
        row.retain(|k, _| {
            matches!(
                k.as_str(),
                "position"
                    | "id"
                    | "origin"
                    | "role"
                    | "current_turn_calls_omitted"
                    | "turn_id"
                    | "timestamp"
                    | "turn_state"
                    | "call_count"
                    | "call_results_omitted"
                    | "content"
            )
        });
        if self.own {
            row.remove("content");
        } else if let Some(Value::String(content)) = row.get_mut("content") {
            let len = content.len();
            if len > 160 {
                content.truncate(content.floor_char_boundary(160));
                row.insert("content_bytes".into(), json!(len));
            }
        }
        let mut tools = std::collections::BTreeMap::<&str, usize>::new();
        for name in parts.iter().filter_map(|p| p["call"]["tool"].as_str()) {
            *tools.entry(name).or_default() += 1;
        }
        if !tools.is_empty() {
            row.insert("tools".into(), json!(tools));
        }
    }

    fn identity(row: &mut Row) {
        row.retain(|k, _| {
            matches!(
                k.as_str(),
                "id" | "turn_id" | "origin" | "timestamp" | "position"
            )
        });
    }

    fn passage(row: &mut Row, query: &str) -> Option<()> {
        let (key, offset, text) = ["submitted_content", "content"]
            .into_iter()
            .find_map(|key| {
                let content = row.get(key)?.as_str()?;
                let text = ConversationService::matching_text(content, query)?;
                Some((key, content.len() - text.len(), text))
            })?;
        Self::identity(row);
        row.insert("start_bytes".into(), json!(offset));
        row.insert(key.into(), Value::String(text));
        Some(())
    }

    fn calls(&self, row: &mut Row, parts: Vec<Value>) -> Option<()> {
        let mut selected = Vec::new();
        let calls = parts.into_iter().filter(|p| p.get("call").is_some());
        for (index, mut part) in calls.enumerate() {
            let ordinal = self
                .window
                .and_then(|w| w.calls.get(index))
                .copied()
                .unwrap_or(index + 1);
            if self.number.is_some_and(|n| n != ordinal as u64) {
                continue;
            }
            let item = &mut part["call"];
            if self.focused {
                item.as_object_mut()?.retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "tool" | "call_id" | "result" | "truncated" | "status"
                    )
                });
            }
            item["number"] = json!(ordinal);
            wrap(self.frame, &mut item["result"]);
            selected.push(part);
        }
        if selected.is_empty() {
            return None;
        }
        Self::identity(row);
        row.insert("parts".into(), Value::Array(selected));
        Some(())
    }
}

// Text is already present once as content. Keep reasoning and skills,
// with the calls numbered in the order they ran.
fn call_index(parts: Vec<Value>) -> Value {
    let mut number = 0;
    let mut displayed = Vec::new();
    for part in parts {
        if let Some(call) = part.get("call") {
            number += 1;
            displayed.push(json!({"type":"tool_call","number":number,
                "tool":call["tool"],"call_id":call["call_id"],"status":call["status"]}));
        } else if part["type"] != "text" {
            displayed.push(part);
        }
    }
    Value::Array(displayed)
}
