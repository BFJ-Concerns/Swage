//! Pages of an authorised, masked record. A continuation repeats the same
//! read under today's grants. Its place holds as long as nothing before it
//! changed, so a record that only grows can be read to its end. Keep rows
//! intact when possible, and use the ordinary text window when even one is
//! too large.

use serde_json::{Map, Value, json};
use swage_core::{DeliveredMaterialFrame, ToolError, replay_digest};
use swage_tool::{context::ToolContext, operation::invalid};

use super::{call_limits, cut_edges, output_window::text_page, require_gateway_state};

pub(super) const PAGE_BYTES: usize = 8192;

/// Beside `changed`, for a reader whose place went with the record it was
/// reading.
const CHANGED: &str = "What you were reading changed after the part you had, so the place \
    you had reached no longer holds. `follow_up` starts the read again from its beginning.";

/// The refusal of a `cursor` that no answer of this read gave.
const UNKNOWN_CURSOR: &str = "That `cursor` is not one this read gave. Send the \
    last answer's `follow_up` as it stands, or leave `cursor` out to start the read again.";

pub(super) fn schema() -> Value {
    json!({"type":"object", "additionalProperties":false, "properties":{
        "max_output_bytes": {"type":"integer","minimum":1,
            "description":"Fewer bytes in one answer than the usual limit. It cannot raise \
                the limit."},
        "cursor":{"type":"string",
            "description":"Arrives inside `follow_up`, the call an answer too long for one \
                part gives for its next part. Send that call as it stands, and never write \
                a `cursor` yourself."}
    }})
}

pub(super) struct Read {
    tool: &'static str,
    args: Value,
    key: &'static str,
    limit: usize,
    pub frame: DeliveredMaterialFrame,
}

impl Read {
    pub async fn new(
        tool: &'static str,
        mut args: Value,
        key: &'static str,
        ctx: &dyn ToolContext,
    ) -> Result<Self, ToolError> {
        let state = require_gateway_state(ctx, tool, "This tool needs a gateway session.")?;
        let session = ctx.session_id().parse().map_err(|_| invalid(tool))?;
        let frame = crate::experimentation::served_delivered_material_frame(state, session).await;
        let configured = ctx
            .as_any()
            .downcast_ref::<crate::tool_executor::GatewayToolContext>()
            .and_then(|c| c.plugin_completion_config())
            .map_or_else(
                || state.active_config().runtime.tools.max_output_bytes,
                |c| c.runtime.tools.max_output_bytes,
            );
        if let Some(obj) = args.as_object_mut() {
            obj.remove("justification");
        }
        // Later calls and search links can repeat free text supplied by
        // the caller. Mask it too before it becomes part of a page.
        swage_core::secret_masking::mask_json_strings(
            &mut args,
            &state.storage.registered_secret_values().current(),
        );
        if !args.is_object() || args.get(key).is_some_and(|v| !v.is_object()) {
            return Err(invalid(tool));
        }
        let limit = call_limits::page_size(&args[key], tool, configured.min(PAGE_BYTES))?;
        Ok(Self {
            tool,
            args,
            key,
            limit,
            frame,
        })
    }

    pub fn arguments(&self) -> &Value {
        &self.args
    }

    /// The most bytes one answer holds beside its header and its tail.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Page a record as it stands, by the list under `rows` where it has
    /// one. Its text can come from outside, so a part cut out of it is
    /// framed as delivered material.
    pub fn page(self, mut value: Value, rows: Option<&'static str>) -> Result<Value, ToolError> {
        if let Some(key) = rows
            && let Some(Value::Array(list)) = value.get_mut(key).map(Value::take)
        {
            // Only repeat a small header. If the header itself is large, it
            // belongs inside the paged content too.
            if value.to_string().len() < PAGE_BYTES / 4 {
                let mut header = value.as_object().expect("a record").clone();
                header.remove(key);
                return self.record(Record {
                    header,
                    items: list
                        .into_iter()
                        .map(|row| Item::row(key, row, true))
                        .collect(),
                    empty: Some(key),
                    ..Record::default()
                });
            }
            value[key] = Value::Array(list);
        }
        let text = value.to_string();
        if self.args[self.key].get("cursor").is_none() && text.len() <= self.limit {
            return Ok(value);
        }
        self.record(Record {
            items: vec![Item::text(OUTPUT, text, true)],
            ..Record::default()
        })
    }

    pub fn record(mut self, record: Record) -> Result<Value, ToolError> {
        let cursor = self
            .args
            .get_mut(self.key)
            .and_then(Value::as_object_mut)
            .and_then(|o| o.remove("cursor"));
        let mut selector = self.args.clone();
        if let Some(view) = selector.get_mut(self.key).and_then(Value::as_object_mut) {
            view.remove("max_output_bytes");
        }
        if selector[self.key].as_object().is_some_and(Map::is_empty) {
            selector
                .as_object_mut()
                .expect("tool arguments")
                .remove(self.key);
        }
        let selector = swage_core::canonical_json_hash(&selector);
        let (mut at, mut offset) = (0, 0);
        if let Some(cursor) = cursor {
            let (place, index, byte): (String, usize, usize) = cursor
                .as_str()
                .and_then(|text| serde_json::from_str(text).ok())
                .ok_or_else(|| ToolError::InvalidParameters {
                    name: self.tool.to_owned(),
                    message: UNKNOWN_CURSOR.to_owned(),
                })?;
            if record.place(&selector, index, byte) != Some(place) {
                return Ok(json!({"changed":true, "note":CHANGED,
                    "follow_up":{"tool":self.tool,"arguments":self.args}}));
            }
            (at, offset) = (index, byte);
        }

        let mut page = record.header.clone();
        if record.items.iter().any(|item| item.listed) {
            page.insert("total_items".into(), json!(record.items.len()));
            page.insert("first_item".into(), json!(at));
        }
        if record.items.is_empty()
            && let Some(key) = record.empty
        {
            page.insert(key.into(), json!([]));
        }
        let mut bytes = 0;
        while let Some(item) = record.items.get(at) {
            let text = item.written();
            if offset == 0 && bytes + text.len() <= self.limit {
                bytes += text.len() + 1;
                self.show(&mut page, item);
                at += 1;
                continue;
            }
            // A long text begins in the room beside what introduces it.
            // Rows start a part of their own.
            let prose = item.value.is_string();
            let room = self.limit.saturating_sub(bytes);
            if bytes > 0 && (!prose || room <= self.limit / 2) {
                break;
            }
            let part = self.fragment(&text, offset, room)?;
            for (name, value) in part {
                if name != OUTPUT {
                    page.insert(name, value);
                } else if let Value::String(cut) = value {
                    bytes += cut.len() + 1;
                    let cut = if item.delivered {
                        self.frame.wrap(&cut)
                    } else {
                        cut
                    };
                    let name = if prose { item.key } else { OUTPUT };
                    page.insert(name.to_owned(), Value::String(cut));
                }
            }
            match page
                .remove("next_offset_bytes")
                .and_then(|next| next.as_u64())
            {
                Some(next) => {
                    offset = next as usize;
                    break;
                }
                None => {
                    at += 1;
                    offset = 0;
                    // A cut row is written as JSON. Whole rows beside its
                    // last part would read as part of it.
                    if !prose {
                        break;
                    }
                }
            }
        }
        page.extend(record.tail.clone());
        let next = if at < record.items.len() {
            let place = record.place(&selector, at, offset).expect("a place within");
            let mut args = self.args.clone();
            args[self.key]["cursor"] = Value::String(json!([place, at, offset]).to_string());
            Some(args)
        } else {
            record.then
        };
        // The cut's own account of itself. This one speaks for the page.
        page.remove("truncated");
        page.remove("follow_up");
        if let Some(args) = next {
            page.insert("truncated".into(), json!(true));
            page.insert(
                "follow_up".into(),
                json!({"tool":self.tool,"arguments":args}),
            );
        }
        Ok(Value::Object(page))
    }

    fn show(&self, page: &mut Map<String, Value>, item: &Item) {
        if item.listed {
            page.entry(item.key)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("rows")
                .push(item.value.clone());
            return;
        }
        let value = match &item.value {
            Value::String(text) if item.delivered => Value::String(self.frame.wrap(text)),
            value => value.clone(),
        };
        page.insert(item.key.into(), value);
    }

    fn fragment(
        &self,
        text: &str,
        offset: usize,
        room: usize,
    ) -> Result<Map<String, Value>, ToolError> {
        let mut page = text_page(
            text,
            room,
            self.tool,
            &json!({"offset_bytes":offset}),
            json!({}),
        )?;
        // These are complete records already masked before cutting. Consume
        // the private edge notes before wrapping a fragment in its frame.
        cut_edges::settle(&mut page, &[]);
        match page {
            Value::Object(page) => Ok(page),
            _ => Err(invalid(self.tool)),
        }
    }
}

/// Where a part of something too large for one page is given, unless it is
/// prose, which keeps its own name.
const OUTPUT: &str = "output";

/// What a read gives, in order.
#[derive(Default)]
pub(super) struct Record {
    /// Small, and repeated on every page.
    pub header: Map<String, Value>,
    pub items: Vec<Item>,
    /// The list to show as empty when there is nothing to list.
    pub empty: Option<&'static str>,
    /// Repeated on every page, after what the page holds.
    pub tail: Map<String, Value>,
    /// The call that goes on once every item has been read.
    pub then: Option<Value>,
}

pub(super) struct Item {
    key: &'static str,
    value: Value,
    listed: bool,
    delivered: bool,
}

impl Item {
    /// One of the list under `key`. `delivered` frames a part cut out of
    /// it. Text inside a row that needs a frame comes with its own.
    pub fn row(key: &'static str, value: Value, delivered: bool) -> Self {
        Self {
            key,
            value,
            listed: true,
            delivered,
        }
    }

    /// Prose under its own name, read a part at a time where it is long.
    pub fn text(key: &'static str, text: String, delivered: bool) -> Self {
        Self::one(key, Value::String(text), delivered)
    }

    pub fn one(key: &'static str, value: Value, delivered: bool) -> Self {
        Self {
            key,
            value,
            listed: false,
            delivered,
        }
    }

    fn written(&self) -> std::borrow::Cow<'_, str> {
        match &self.value {
            Value::String(text) => text.into(),
            value => value.to_string().into(),
        }
    }
}

impl Record {
    /// Names what was read up to here. `None` where there is no such place.
    fn place(&self, selector: &str, at: usize, offset: usize) -> Option<String> {
        let mut read = selector.to_owned();
        for item in self.items.get(..at)? {
            read.push('\n');
            read.push_str(&item.written());
        }
        if offset > 0 {
            read.push('\n');
            read.push_str(self.items.get(at)?.written().get(..offset)?);
        }
        Some(replay_digest(&read))
    }
}
