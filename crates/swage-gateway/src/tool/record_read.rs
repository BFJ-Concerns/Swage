//! Pages of an authorised, masked record. A continuation repeats the same
//! read under today's grants. A position only applies to the snapshot it
//! came from. Keep rows intact when possible, and use the ordinary text
//! window when even one row is too large.

use serde_json::{Value, json};
use swage_core::{DeliveredMaterialFrame, ToolError, replay_digest};
use swage_tool::{context::ToolContext, operation::invalid};

use super::{call_limits, cut_edges, output_window::text_page, require_gateway_state};

pub(super) const PAGE_BYTES: usize = 8192;

/// Beside `changed`, for a reader whose place went with the record it was
/// reading.
const CHANGED: &str = "What you were reading changed after the part you had, so the place \
    you had reached no longer holds. `follow_up` starts the read again from its beginning.";

/// The refusal of a `cursor` that no answer of this read gave.
#[expect(dead_code, reason = "awaits the answer that carries it")]
pub(super) const UNKNOWN_CURSOR: &str = "That `cursor` is not one this read gave. Send the \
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

    pub fn page(
        mut self,
        mut value: Value,
        rows: Option<&str>,
        source: &str,
    ) -> Result<Value, ToolError> {
        let cursor = self
            .args
            .get_mut(self.key)
            .and_then(Value::as_object_mut)
            .and_then(|o| o.remove("cursor"));
        let mut selector = self.args.clone();
        if let Some(view) = selector.get_mut(self.key).and_then(Value::as_object_mut) {
            view.remove("max_output_bytes");
        }
        if selector[self.key].as_object().is_some_and(|v| v.is_empty()) {
            selector
                .as_object_mut()
                .expect("tool arguments")
                .remove(self.key);
        }
        let revision = replay_digest(&format!(
            "{source}\n{}\n{value}",
            swage_core::canonical_json_hash(&selector)
        ));
        let bad = || invalid(self.tool);
        let (index, offset) = if let Some(cursor) = cursor {
            let (version, index, offset): (String, usize, usize) =
                serde_json::from_str(cursor.as_str().ok_or_else(bad)?).map_err(|_| bad())?;
            if version != revision {
                return Ok(json!({"changed":true, "note":CHANGED,
                    "follow_up":{"tool":self.tool,"arguments":self.args}}));
            }
            (index, offset)
        } else {
            (0, 0)
        };

        // Only repeat a small header. If the header itself is large, it
        // belongs inside the paged content too.
        let mut header = json!({});
        let mut items = None;
        if let Some(key) = rows
            && value[key].is_array()
        {
            let data = value[key].take();
            if value.to_string().len() < PAGE_BYTES / 4 {
                header = value.take();
                items = Some((key, data));
            } else {
                value[key] = data;
            }
        }
        let (next, mut page) = if let Some((key, Value::Array(mut list))) = items {
            let count = list.len();
            if index > count || (index == count && (count != 0 || offset != 0)) {
                return Err(bad());
            }
            header["total_items"] = json!(count);
            header["first_item"] = json!(index);
            let mut bytes = 0;
            let mut end = index;
            if offset == 0 {
                for row in &list[index..] {
                    bytes += row.to_string().len() + 1;
                    if bytes > self.limit {
                        break;
                    }
                    end += 1;
                }
            }
            if end == index && index < count {
                let (next, fragment) = self.fragment(&list[index].to_string(), offset)?;
                header.as_object_mut().expect("record header").remove(key);
                header
                    .as_object_mut()
                    .expect("record header")
                    .extend(fragment.as_object().expect("text page").clone());
                let next = next
                    .map(|byte| (index, byte))
                    .or_else(|| (index + 1 < count).then_some((index + 1, 0)));
                (next, header)
            } else {
                header[key] = Value::Array(list.drain(index..end).collect());
                ((end < count).then_some((end, 0)), header)
            }
        } else {
            if index != 0 {
                return Err(bad());
            }
            let text = value.to_string();
            if offset == 0 && text.len() <= self.limit {
                return Ok(value);
            }
            let (next, page) = self.fragment(&text, offset)?;
            (next.map(|byte| (0, byte)), page)
        };
        if let Some((index, offset)) = next {
            self.args[self.key]["cursor"] =
                Value::String(json!([revision, index, offset]).to_string());
            page["truncated"] = json!(true);
            page["follow_up"] = json!({"tool":self.tool,"arguments":self.args});
        }
        Ok(page)
    }

    fn fragment(&self, text: &str, offset: usize) -> Result<(Option<u64>, Value), ToolError> {
        let mut page = text_page(
            text,
            self.limit,
            self.tool,
            &json!({"offset_bytes":offset}),
            json!({}),
        )?;
        // These are complete records already masked before cutting. Consume
        // the private edge notes before wrapping a fragment in its frame.
        cut_edges::settle(&mut page, &[]);
        page.as_object_mut().expect("text page").remove("follow_up");
        if let Some(Value::String(output)) = page.get_mut("output") {
            *output = self.frame.wrap(output);
        }
        Ok((page["next_offset_bytes"].as_u64(), page))
    }
}
