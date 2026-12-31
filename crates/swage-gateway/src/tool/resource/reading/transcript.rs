//! What an agent reads of the masked transcript a route returns. A thread's
//! first read is short, or whole where it fits, and `view` goes on from it.
//! Message ids name branch copies unambiguously. A call's number on its
//! message survives providers reusing a call id in later rounds.

use std::collections::HashSet;

use serde_json::{Map, from_value, json, to_value};
use swage_protocol::client::conversation::{
    ConversationCompaction, MessageOrigin, MessagePart, MessageView,
};
use swage_tool::operation::invalid;
use uuid::Uuid;

use super::{Answer, Call, Receipt, ToolError, Value, View, async_trait, wording};
use crate::{
    handlers::conversations::SummarisedMessages,
    service::{
        MessageProvenance, SearchHits, matches_in_thread, result_from_match, text_from_match,
    },
    tool::record_read::{self, Item, Read, Record},
};

pub(super) struct Thread;
pub(super) struct Search;
pub(super) struct Turn;

type Row = Map<String, Value>;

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

fn refuse(tool: &str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: tool.to_owned(),
        message: message.into(),
    }
}

fn object(value: Value) -> Row {
    match value {
        Value::Object(fields) => fields,
        _ => Row::new(),
    }
}

fn note(text: impl Into<String>) -> Row {
    Row::from_iter([("note".to_owned(), Value::String(text.into()))])
}

#[async_trait]
impl Receipt for Thread {
    async fn changed(&self, answer: Answer<'_>) -> Value {
        let thread = &answer.value["id"];
        json!({"id":thread,"state":answer.value["state"],"session_id":answer.value["session_id"],
            "open":open(thread)})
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
        let mut header = object(answer.value);
        let mut items = Vec::new();
        for key in ["assistant_response", "structured_output"] {
            if header.get(key).is_some_and(|value| !value.is_null())
                && let Some(value) = header.remove(key)
            {
                items.push(Item::one(key, value, false));
            }
        }
        read.record(Record {
            header,
            items,
            ..Record::default()
        })
    }
}

#[async_trait]
impl View for Search {
    fn schema(&self) -> Value {
        record_read::schema()
    }

    async fn read(
        &self,
        mut answer: Answer<'_>,
        call: &Call,
        view: Option<&Value>,
    ) -> Result<Value, ToolError> {
        let read = request(&answer, call, view).await?;
        let sources = answer
            .provenance
            .get::<SearchHits>()
            .ok_or_else(|| invalid(answer.caller.tool))?;
        let find = &read.arguments()["query"]["text"];
        let mut items = Vec::new();
        let hits = answer.value["matches"].as_array_mut().into_iter().flatten();
        for (hit, source) in hits.zip(&sources.0) {
            let mut next = open(&hit["thread_id"]);
            next["arguments"]["view"] = json!({"message_id":hit["message_id"],"find":find});
            if let Some(number) = source.number {
                next["arguments"]["view"]["call"] = json!(number);
            }
            let outside = source.delivered || source.number.is_some();
            if outside && let Some(excerpt) = hit["excerpt"].as_str() {
                hit["excerpt"] = json!(read.frame.wrap(excerpt));
            }
            hit["open"] = next;
            items.push(Item::row("matches", hit.take(), outside));
        }
        let later = answer.value["next_cursor"].as_str().map(|cursor| {
            let mut args = read.arguments().clone();
            args["query"]["cursor"] = json!(cursor);
            if let Some(view) = args.get_mut("view").and_then(Value::as_object_mut) {
                view.remove("cursor");
            }
            args
        });
        let first = call.query.get("cursor").is_none_or(Value::is_null);
        let tail = if items.is_empty() && first {
            note(wording::NO_CONVERSATION_HOLDS_IT)
        } else {
            Row::new()
        };
        read.record(Record {
            header: Row::new(),
            items,
            empty: Some("matches"),
            tail,
            then: later,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Detail {
    Outline,
    Speech,
}

/// What a `view` asks for.
enum Choice<'a> {
    First,
    Find(&'a str),
    Message(&'a str),
    Passage(&'a str, &'a str),
    Call(&'a str, u64, Option<&'a str>),
    From(&'a str, Detail),
    Stretch(u64),
    StretchMessages(u64, Detail),
    All(Detail),
    Queued,
}

impl<'a> Choice<'a> {
    fn of(view: &'a Value) -> Result<Self, &'static str> {
        let detail = match view["detail"].as_str() {
            None => None,
            Some("queued") => Some(None),
            Some("speech") => Some(Some(Detail::Speech)),
            Some(_) => Some(Some(Detail::Outline)),
        };
        Ok(
            match (
                view["message_id"].as_str(),
                view["call"].as_u64(),
                view["find"].as_str(),
                view["stretch"].as_u64(),
                detail,
            ) {
                (None, Some(_), ..) => return Err(wording::CALL_NEEDS_MESSAGE),
                (None, None, None, None, None) => Self::First,
                (None, None, None, None, Some(None)) => Self::Queued,
                (None, None, None, None, Some(Some(detail))) => Self::All(detail),
                (None, None, None, Some(n), None) => Self::Stretch(n),
                (None, None, None, Some(n), Some(Some(detail))) => Self::StretchMessages(n, detail),
                (None, None, Some(find), None, None) => Self::Find(find),
                (Some(id), None, None, None, None) => Self::Message(id),
                (Some(id), None, None, None, Some(Some(detail))) => Self::From(id, detail),
                (Some(id), None, Some(find), None, None) => Self::Passage(id, find),
                (Some(id), Some(call), find, None, None) => Self::Call(id, call, find),
                _ => return Err(wording::FIELDS_APART),
            },
        )
    }
}

#[async_trait]
impl View for Thread {
    fn schema(&self) -> Value {
        let mut schema = record_read::schema();
        let fields = &mut schema["properties"];
        fields["detail"] = json!({"enum":["outline","speech","queued"],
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
        fields["stretch"] =
            json!({"type":"integer","minimum":1,"description":wording::STRETCH_FIELD});
        schema
    }

    fn replaces_query(&self) -> bool {
        true
    }

    async fn read(
        &self,
        mut answer: Answer<'_>,
        call: &Call,
        view: Option<&Value>,
    ) -> Result<Value, ToolError> {
        let read = request(&answer, call, view).await?;
        // A text to find is repeated in the calls that open its matches, so
        // it is taken from the arguments once they are masked.
        let choice = Choice::of(&read.arguments()["view"])
            .map_err(|message| refuse(answer.caller.tool, message))?;
        let value = answer.value.take();
        let thread = Transcript::of(value, &answer, &read).await?;
        let record = match choice {
            Choice::First => thread.first_read(&read)?,
            Choice::Find(find) => thread.find(find, call)?,
            Choice::Message(id) => thread.message(id)?,
            Choice::Passage(id, find) => thread.passage(id, find)?,
            Choice::Call(id, number, find) => thread.call(id, number, find)?,
            Choice::From(id, detail) => {
                let from = thread.position(id)?;
                thread.rows(detail, |index, _| index >= from)?
            }
            Choice::Stretch(number) => thread.stretch(number)?,
            Choice::StretchMessages(number, detail) => {
                let (_, held) = thread.numbered_stretch(number)?;
                thread.rows(detail, |_, message| held.contains(&message.id))?
            }
            Choice::All(detail) => thread.rows(detail, |_, _| true)?,
            Choice::Queued => thread.queued(),
        };
        read.record(record)
    }
}

/// Whether a turn's agent has in view the messages of its thread that no
/// stretch covers. An installed program keeps and shortens a conversation by
/// itself. Otherwise the turn's own record tells of history left out: by the
/// assembly, for a budget, or for notes on repeated failures. A cut that
/// saved a stretch took only what that covers.
async fn history_in_view(
    storage: &dyn swage_storage::Storage,
    session: Uuid,
    turn: Option<Uuid>,
    stretches: &[ConversationCompaction],
) -> Result<bool, swage_core::StorageError> {
    let Some(turn) = turn else {
        return Ok(true);
    };
    if !storage
        .list_program_turn_calls(vec![session])
        .await?
        .is_empty()
    {
        return Ok(false);
    }
    let report: Value = storage
        .get_snapshot(turn)
        .await?
        .and_then(|report| serde_json::from_str(&report).ok())
        .unwrap_or_default();
    let rows = |key: &str| report[key].as_array().into_iter().flatten();
    let cuts = rows("compaction_applied")
        .filter(|cut| cut["messages_removed"].as_u64().is_some_and(|n| n > 0))
        .count();
    let saved = stretches.iter().filter(|s| s.turn_id == turn).count();
    let omitted = rows("declared_omissions").any(|left| left["element"] == "history");
    Ok(cuts <= saved && !omitted)
}

/// A thread as its route returned it, taken apart.
struct Transcript<'a> {
    tool: &'static str,
    /// What the route says of the thread beside its messages.
    header: Row,
    /// The thread's id, for a reading of a part of it.
    id: Value,
    /// Its conversation, and how many other threads that has.
    session: Value,
    others: usize,
    messages: Vec<MessageView>,
    queued: Vec<Value>,
    stretches: Vec<(ConversationCompaction, HashSet<Uuid>)>,
    /// The messages whose text one of them covers.
    summarised: &'a HashSet<Uuid>,
    provenance: &'a MessageProvenance,
    frame: &'a swage_core::DeliveredMaterialFrame,
    /// The turn that reads the thread it runs on itself.
    own_turn: Option<Uuid>,
    /// Whether its agent has in view every message no stretch covers.
    in_view: bool,
    /// Whether a stretch covers calls of that turn.
    turn_summarised: bool,
}

impl<'a> Transcript<'a> {
    async fn of(value: Value, answer: &'a Answer<'_>, read: &'a Read) -> Result<Self, ToolError> {
        let caller = answer.caller;
        let unread = |error: serde_json::Error| ToolError::ExecutionFailed {
            name: caller.tool.to_owned(),
            message: error.to_string(),
        };
        let mut header = object(value);
        // A socket opening a view, or a message on its way through one, is
        // the page's affair.
        header.remove("arriving");
        header.remove("view");
        let mut taken = |key: &str| header.remove(key).unwrap_or_else(|| json!([]));
        let messages: Vec<MessageView> = from_value(taken("messages")).map_err(unread)?;
        let texts: Vec<ConversationCompaction> =
            from_value(taken("compactions")).map_err(unread)?;
        let queued: Vec<Value> = from_value(taken("queued")).map_err(unread)?;
        let provenance = answer.provenance.get::<MessageProvenance>();
        let summarised = answer.provenance.get::<SummarisedMessages>();
        let (Some(provenance), Some(summarised)) = (provenance, summarised) else {
            return Err(invalid(caller.tool));
        };
        let id = header
            .get("root_thread_id")
            .unwrap_or(&header["id"])
            .clone();
        let session = header.get("session_id").unwrap_or(&header["id"]).clone();
        header.insert("message_count".into(), json!(messages.len()));
        header.insert("queued_count".into(), json!(queued.len()));

        let state = crate::tool::require_gateway_state(
            answer.context,
            caller.tool,
            "This tool needs a gateway session.",
        )?;
        let failed = |error: swage_core::StorageError| ToolError::ExecutionFailed {
            name: caller.tool.to_owned(),
            message: error.to_string(),
        };
        let threads = match session.as_str().and_then(|id| id.parse().ok()) {
            Some(id) => state.storage.list_by_session(id).await.map_err(failed)?,
            None => Vec::new(),
        };
        let mut own = session == json!(caller.session_id);
        if own && let Some(turn) = caller.turn_id {
            let turn = state.storage.get_turn(turn).await.map_err(failed)?;
            own = turn.is_none_or(|turn| id == json!(turn.thread_id));
        }
        let own_turn = caller.turn_id.filter(|_| own);
        if own {
            header.insert("own_conversation".into(), json!(true));
        }
        let in_view = own
            && history_in_view(state.storage.as_ref(), caller.session_id, own_turn, &texts)
                .await
                .map_err(failed)?;
        let turn_summarised = own_turn.is_some()
            && messages.iter().any(|message| {
                message.turn_id == own_turn && summarised.calls.contains(&message.id)
            });
        Ok(Self {
            tool: caller.tool,
            header,
            id,
            session,
            others: threads.len().saturating_sub(1),
            messages,
            queued,
            stretches: texts
                .into_iter()
                .zip(summarised.each.iter().cloned())
                .collect(),
            summarised: &summarised.texts,
            provenance,
            frame: &read.frame,
            own_turn,
            in_view,
            turn_summarised,
        })
    }

    /// The whole thread where that fits, and otherwise what it is about and
    /// what came since, with how to read what is left out.
    fn first_read(&self, read: &Read) -> Result<Record, ToolError> {
        // What an agent already has in view is an outline however short.
        if !self.in_view {
            let rows = self
                .messages
                .iter()
                .map(|message| self.whole(message))
                .collect::<Result<Vec<_>, _>>()?;
            let bytes: usize = rows.iter().map(|row| row.to_string().len() + 1).sum();
            if bytes <= read.limit() {
                return Ok(Record {
                    header: self.header.clone(),
                    items: self.items(self.messages.iter().zip(rows)),
                    empty: Some("messages"),
                    tail: self.first_note(wording::WHOLE.to_owned()),
                    then: None,
                });
            }
        }
        let mut record = self.rows(Detail::Outline, |_, message| {
            !self.summarised.contains(&message.id)
        })?;
        let mut items = Vec::new();
        if !self.in_view {
            // As the agent working in it is given it: the last account, and
            // the summaries it does not take in yet.
            let account = self
                .stretches
                .iter()
                .rev()
                .find_map(|(text, _)| Some((text.sequence, text.account.clone()?)));
            let through = account.as_ref().map_or(0, |(sequence, _)| *sequence);
            if let Some((sequence, account)) = account {
                record
                    .header
                    .insert("account_through_stretch".into(), json!(sequence));
                items.push(Item::text("account", account, false));
            }
            let since: Vec<_> = self
                .stretches
                .iter()
                .filter(|(text, _)| text.sequence > through)
                .map(|(text, _)| text.summary.as_str())
                .collect();
            if !since.is_empty() {
                items.push(Item::text("summary", since.join("\n\n"), false));
            }
        }
        items.extend(self.stretches.iter().map(|(text, held)| {
            let mut row = Row::from_iter([("number".to_owned(), json!(text.sequence))]);
            row.extend(self.ends(held));
            Item::row("stretches", Value::Object(row), false)
        }));
        items.append(&mut record.items);
        record.items = items;
        if !self.in_view && !self.stretches.is_empty() {
            record.tail = self.first_note(wording::compacted());
        }
        Ok(record)
    }

    fn ends(&self, held: &HashSet<Uuid>) -> Row {
        let mut within = self.messages.iter().filter(|m| held.contains(&m.id));
        let first = within.next();
        let mut ends = Row::new();
        for (name, message) in [("first", first), ("last", within.next_back().or(first))] {
            if let Some(m) = message {
                ends.insert(
                    name.into(),
                    json!({"position":m.position,"id":m.id,"timestamp":m.timestamp}),
                );
            }
        }
        ends
    }

    /// The note of a reading that might be taken for all there is.
    fn first_note(&self, text: String) -> Row {
        let mut tail = note(text + &wording::other_threads(self.others));
        if self.others > 0 {
            tail.insert(
                "other_threads".into(),
                json!({"tool":"conversation","arguments":{
                    "operation":"list_conversation_branches","path":{"id":self.session}}}),
            );
        }
        tail
    }

    fn rows(
        &self,
        detail: Detail,
        kept: impl Fn(usize, &MessageView) -> bool,
    ) -> Result<Record, ToolError> {
        let listed: Vec<_> = self
            .messages
            .iter()
            .enumerate()
            .filter(|(index, message)| kept(*index, message))
            .map(|(_, message)| message)
            .collect();
        // One summarised message among them is one the agent has lost, and
        // the note speaks for them all. Then they all show their text.
        let in_view = self.in_view && !listed.iter().any(|m| self.summarised.contains(&m.id));
        let rows = listed
            .into_iter()
            .map(|message| {
                let row = match detail {
                    Detail::Outline => self.outline(message, in_view),
                    Detail::Speech => self.speech(message)?,
                };
                Ok((message, row))
            })
            .collect::<Result<Vec<_>, ToolError>>()?;
        let calls = self.messages.iter().map(|m| m.tool_calls().count()).sum();
        let tail = match detail {
            Detail::Outline if in_view => self.first_note(wording::own(
                !self.stretches.is_empty(),
                self.turn_summarised,
            )),
            Detail::Outline => self.first_note(wording::outline(calls)),
            Detail::Speech if calls > 0 => self.first_note(wording::speech(calls)),
            Detail::Speech => Row::new(),
        };
        Ok(Record {
            header: self.header.clone(),
            items: self.items(rows),
            empty: Some("messages"),
            tail,
            then: None,
        })
    }

    fn items<'m>(&self, rows: impl IntoIterator<Item = (&'m MessageView, Value)>) -> Vec<Item> {
        rows.into_iter()
            .map(|(message, row)| {
                // A whole message has its calls' results in it.
                let outside = self.is_delivered(message) || row.get("parts").is_some();
                Item::row("messages", row, outside)
            })
            .collect()
    }

    fn queued(&self) -> Record {
        let items = self.queued.iter().map(|queued| {
            let mut queued = queued.clone();
            let outside = queued["origin"] != "user";
            if outside && let Some(text) = queued["content"].as_str() {
                queued["content"] = json!(self.frame.wrap(text));
            }
            Item::row("queued", queued, outside)
        });
        Record {
            header: self.header.clone(),
            items: items.collect(),
            empty: Some("queued"),
            ..Record::default()
        }
    }

    fn find(&self, find: &str, call: &Call) -> Result<Record, ToolError> {
        let matches = matches_in_thread(self.messages.clone(), find)
            .map_err(|error| refuse(self.tool, error.to_string()))?;
        let mut items = Vec::new();
        for hit in matches.found {
            let message = &self.messages[hit.message];
            let outside = hit.call.is_some() || self.is_delivered(message);
            let mut row = Row::from_iter([
                ("message_id".to_owned(), json!(message.id)),
                ("position".to_owned(), json!(message.position)),
                ("timestamp".to_owned(), json!(message.timestamp)),
            ]);
            let mut view = json!({"message_id":message.id,"find":matches.holds});
            if let Some(number) = hit.call {
                row.insert("call".into(), json!(number));
                let tool = message.tool_calls().nth(number - 1).map(|call| &call.tool);
                row.insert("tool".into(), json!(tool));
                view["call"] = json!(number);
            } else {
                row.insert("origin".into(), json!(message.origin));
            }
            let excerpt = if outside {
                self.frame.wrap(&hit.excerpt)
            } else {
                hit.excerpt
            };
            row.insert("excerpt".into(), json!(excerpt));
            row.insert(
                "open".into(),
                json!({"tool":self.tool,"arguments":{
                    "operation":call.operation,"path":call.path,"view":view}}),
            );
            items.push(Item::row("matches", Value::Object(row), outside));
        }
        let tail = if items.is_empty() {
            self.first_note(wording::NOTHING_FOUND.to_owned())
        } else if matches.words_apart {
            note(wording::WORDS_FOUND_APART)
        } else {
            Row::new()
        };
        Ok(Record {
            header: self.part(),
            items,
            empty: Some("matches"),
            tail,
            then: None,
        })
    }

    fn stretch(&self, number: u64) -> Result<Record, ToolError> {
        let (text, held) = self.numbered_stretch(number)?;
        let mut header = self.part();
        header.insert("number".into(), json!(text.sequence));
        header.extend(self.ends(held));
        Ok(Record {
            header,
            items: vec![Item::text("summary", text.summary.clone(), false)],
            ..Record::default()
        })
    }

    fn numbered_stretch(
        &self,
        number: u64,
    ) -> Result<&(ConversationCompaction, HashSet<Uuid>), ToolError> {
        self.stretches
            .iter()
            .find(|(text, _)| text.sequence as u64 == number)
            .ok_or_else(|| refuse(self.tool, wording::no_such_stretch(self.stretches.len())))
    }

    /// The header of a reading of one part of the thread.
    fn part(&self) -> Row {
        Row::from_iter([("thread_id".to_owned(), self.id.clone())])
    }

    fn position(&self, id: &str) -> Result<usize, ToolError> {
        id.parse::<Uuid>()
            .ok()
            .and_then(|id| self.messages.iter().position(|message| message.id == id))
            .ok_or_else(|| refuse(self.tool, wording::NO_SUCH_MESSAGE))
    }

    /// A message by itself: what is known of it, each of its texts, its
    /// calls by number, and then the reasoning and skills recorded with it.
    /// Those are part of the message and nothing else reads them, so they
    /// stay, after what the agent is likely to have come for.
    fn message(&self, id: &str) -> Result<Record, ToolError> {
        let message = &self.messages[self.position(id)?];
        let delivered = self.is_delivered(message);
        let mut fields = self.fields(message)?;
        let mut items = Vec::new();
        for (key, value) in ["submitted_content", "content", "attachments"]
            .into_iter()
            .filter_map(|key| Some((key, fields.remove(key)?)))
            .collect::<Vec<_>>()
        {
            items.push(Item::one(key, value, delivered));
        }
        if message.tool_calls().next().is_some() {
            fields.insert("call_results_omitted".into(), json!(true));
        }
        items.insert(0, Item::one("message", Value::Object(fields), delivered));
        for (index, call) in message.tool_calls().enumerate() {
            items.push(Item::row(
                "calls",
                json!({"number":index + 1,"tool":call.tool,"call_id":call.call_id,
                    "status":call.status}),
                false,
            ));
        }
        for part in &message.parts {
            if !matches!(
                part,
                MessagePart::Text { .. } | MessagePart::ToolCall { .. }
            ) {
                items.push(Item::row("parts", self.written(part)?, false));
            }
        }
        Ok(Record {
            header: self.part(),
            items,
            ..Record::default()
        })
    }

    fn passage(&self, id: &str, find: &str) -> Result<Record, ToolError> {
        let message = &self.messages[self.position(id)?];
        for (key, text) in [
            ("submitted_content", message.submitted_content.as_ref()),
            ("content", Some(&message.content)),
        ] {
            if let Some(text) = text
                && let Some(passage) = text_from_match(text, find)
                    .map_err(|error| refuse(self.tool, error.to_string()))?
            {
                return Ok(self.found_in(
                    message,
                    vec![Item::text(key, passage, self.is_delivered(message))],
                ));
            }
        }
        Ok(self.not_found_in(message))
    }

    fn call(&self, id: &str, number: u64, find: Option<&str>) -> Result<Record, ToolError> {
        let message = &self.messages[self.position(id)?];
        let calls = message.tool_calls().count();
        let call = usize::try_from(number)
            .ok()
            .and_then(|number| message.tool_calls().nth(number.checked_sub(1)?))
            .ok_or_else(|| refuse(self.tool, wording::no_such_call(calls)))?;
        let mut fields = object(self.written(call)?);
        let result = fields.remove("result").filter(|result| !result.is_null());
        fields.retain(|_, value| !value.is_null());
        fields.insert("number".into(), json!(number));
        if let Some(find) = find {
            let passage = match &result {
                Some(result) => result_from_match(result, find)
                    .map_err(|error| refuse(self.tool, error.to_string()))?,
                None => None,
            };
            let Some(passage) = passage else {
                return Ok(self.not_found_in(message));
            };
            // The arguments were not asked for and can be long.
            fields.retain(|key, _| matches!(key.as_str(), "number" | "tool" | "call_id"));
            return Ok(self.found_in(
                message,
                vec![
                    Item::one("call", Value::Object(fields), false),
                    Item::text("result", passage, true),
                ],
            ));
        }
        let mut items = vec![Item::one("call", Value::Object(fields), false)];
        items.extend(result.map(|result| match result {
            Value::String(text) => Item::text("result", text, true),
            other => Item::text("result", other.to_string(), true),
        }));
        Ok(Record {
            header: self.around(message),
            items,
            ..Record::default()
        })
    }

    fn found_in(&self, message: &MessageView, items: Vec<Item>) -> Record {
        let mut header = self.around(message);
        header.insert("starts_at_match".into(), json!(true));
        Record {
            header,
            items,
            ..Record::default()
        }
    }

    fn not_found_in(&self, message: &MessageView) -> Record {
        Record {
            header: self.around(message),
            tail: note(wording::NOT_FOUND_THERE),
            ..Record::default()
        }
    }

    /// The header of a reading of one part of `message`.
    fn around(&self, message: &MessageView) -> Row {
        let mut header = self.part();
        header.insert(
            "message".into(),
            json!({"id":message.id,"position":message.position,"origin":message.origin,
                "turn_id":message.turn_id,"timestamp":message.timestamp}),
        );
        header
    }

    fn is_delivered(&self, message: &MessageView) -> bool {
        self.provenance.is_delivered(message.id) || message.origin == MessageOrigin::Tool
    }

    fn written(&self, value: &impl serde::Serialize) -> Result<Value, ToolError> {
        to_value(value).map_err(|error| ToolError::ExecutionFailed {
            name: self.tool.to_owned(),
            message: error.to_string(),
        })
    }

    /// A message without its parts, which hold its text a second time.
    fn fields(&self, message: &MessageView) -> Result<Row, ToolError> {
        let mut row = object(self.written(message)?);
        row.remove("parts");
        row.remove("thread_id");
        row.retain(|_, value| !value.is_null());
        Ok(row)
    }

    /// Every read is itself a call of the current turn. Its growing account
    /// is before the agent already, and must not move a reader paging
    /// through earlier messages.
    fn grows_as_it_is_read(&self, message: &MessageView) -> bool {
        self.own_turn.is_some() && message.turn_id == self.own_turn
    }

    fn outline(&self, message: &MessageView, in_view: bool) -> Value {
        const PREVIEW: usize = 160;
        let mut row = Row::from_iter([
            ("position".to_owned(), json!(message.position)),
            ("id".to_owned(), json!(message.id)),
            ("origin".to_owned(), json!(message.origin)),
            ("role".to_owned(), json!(message.role)),
            ("turn_id".to_owned(), json!(message.turn_id)),
            ("turn_state".to_owned(), json!(message.turn_state)),
            ("timestamp".to_owned(), json!(message.timestamp)),
        ]);
        row.retain(|_, value| !value.is_null());
        if !in_view {
            let cut = message.content.floor_char_boundary(PREVIEW);
            let preview = &message.content[..cut];
            let preview = if self.is_delivered(message) {
                self.frame.wrap(preview)
            } else {
                preview.to_owned()
            };
            row.insert("content".into(), json!(preview));
            if cut < message.content.len() {
                row.insert("content_bytes".into(), json!(message.content.len()));
            }
        }
        self.count_calls(message, &mut row);
        Value::Object(row)
    }

    fn speech(&self, message: &MessageView) -> Result<Value, ToolError> {
        let mut row = self.framed_fields(message)?;
        self.count_calls(message, &mut row);
        Ok(Value::Object(row))
    }

    fn whole(&self, message: &MessageView) -> Result<Value, ToolError> {
        let mut row = self.framed_fields(message)?;
        let mut parts = Vec::new();
        let mut number = 0;
        for part in &message.parts {
            if matches!(part, MessagePart::Text { .. }) {
                continue;
            }
            let mut part = self.written(part)?;
            if let Some(call) = part.get_mut("call").and_then(Value::as_object_mut) {
                number += 1;
                call.retain(|_, value| !value.is_null());
                if let Some(result) = call.get_mut("result") {
                    let text = match result.take() {
                        Value::String(text) => text,
                        other => other.to_string(),
                    };
                    *result = json!(self.frame.wrap(&text));
                }
                call.insert("number".into(), json!(number));
            }
            parts.push(part);
        }
        if !parts.is_empty() {
            row.insert("parts".into(), Value::Array(parts));
        }
        Ok(Value::Object(row))
    }

    fn framed_fields(&self, message: &MessageView) -> Result<Row, ToolError> {
        let mut row = self.fields(message)?;
        if self.is_delivered(message) {
            for key in ["content", "submitted_content"] {
                if let Some(Value::String(text)) = row.get_mut(key) {
                    *text = self.frame.wrap(text);
                }
            }
        }
        Ok(row)
    }

    fn count_calls(&self, message: &MessageView, row: &mut Row) {
        if self.grows_as_it_is_read(message) {
            row.insert("current_turn_calls_omitted".into(), json!(true));
            return;
        }
        let mut tools = std::collections::BTreeMap::<&str, usize>::new();
        for call in message.tool_calls() {
            *tools.entry(&call.tool).or_default() += 1;
        }
        let count: usize = tools.values().sum();
        row.insert("call_count".into(), json!(count));
        if count > 0 {
            row.insert("tools".into(), json!(tools));
            row.insert("call_results_omitted".into(), json!(true));
        }
    }
}
