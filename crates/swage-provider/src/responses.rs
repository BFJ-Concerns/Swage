//! OpenAI Responses API provider.
//!
//! Speaks `POST /v1/responses` — the envelope GPT-family models are addressed
//! with by their native harness. Configure `protocol = "openai-responses"` on
//! an endpoint carrying GPT-family models (the operator-run proxy is the type
//! case) so requests reach the model in its trained shape; generic
//! OpenAI-compatible endpoints (Ollama, Azure, custom) stay on the Chat
//! Completions adapter in `openai.rs`, which remains the right envelope for
//! them.

use std::collections::BTreeMap;
use std::pin::Pin;
use swage_protocol::plugin::provider_call::ProviderCallPurpose;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, ContentPart, EffortCapability,
    FinishReason, NativeReasoning, NativeReasoningFormat, ProviderAttemptDestination,
    ProviderContentBlockWitness, ProviderError, ProviderResponseWitness, Role, StreamChunk,
    ToolCall, ToolCompletionRequest, ToolCompletionResponse, ToolReplayPart,
};

use crate::openai::{is_openai_reasoning_model, model_effort_capability, openai_reasoning_effort};
use crate::retry::{Correction, resend_stream, resend_whole};

use crate::http::{HttpClient, SseEvent, StreamResponseMetadata, request_destination};
use crate::provider::{
    CallObservation, CallReport, LlmProvider, ModelOutputWitness, ProviderConfig, ReasoningOrigin,
    spawn_stream_forwarder, stream_ended_early,
};

/// The name this adapter's reasoning is kept under when its configuration
/// names no provider.
const ADAPTER: &str = "openai-responses";

const RESPONSES_PATH: &str = "/responses";

/// What a response's output items carried: the reply's text, the function
/// calls asked for, and whether the model refused.
#[derive(Debug, Default)]
struct ResponseOutput {
    text: String,
    calls: Vec<ToolCall>,
    refused: bool,
}

/// Enumerated divergences from the native GPT harness's Responses request,
/// recorded in the provider snapshot so every capture comparison reads them
/// beside the body. Each entry names its permitted category.
const RESPONSES_REQUEST_DIVERGENCES: &[(&str, &str)] = &[
    (
        "vendor_dynamic_context",
        "client_metadata carries the native harness's per-session identifiers, injected at \
         run time; prompt_cache_key is sent as Swage's session id where the native harness \
         sends its own",
    ),
    (
        "vendor_dynamic_context",
        "reasoning.context pairs with the native harness's own handling of earlier \
         reasoning; Swage sends its earlier reasoning items back in the input instead",
    ),
    (
        "vendor_tool_material",
        "the native harness declares its own tools inside an additional_tools input item \
         and sends tool_choice unconditionally; Swage instead sends its own tools as the \
         top-level tools array (Swage-supplied substance, outside parity scope) with \
         tool_choice only when tools exist",
    ),
];

// ---------------------------------------------------------------------------
// Request wire types
// ---------------------------------------------------------------------------

/// Request body for POST /responses.
#[derive(Serialize)]
struct ResponsesRequest {
    model: String,
    input: Vec<ResponseItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ResponsesTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<String>,
    /// The native GPT harness pins one tool call per step
    /// (native-gpt-5.6-luna.json in the parity evidence); matching it
    /// addresses the model in its trained shape.
    parallel_tool_calls: bool,
    /// Never persist responses vendor-side — the local record is the record.
    store: bool,
    /// `reasoning.encrypted_content` for a reasoning model: with nothing
    /// stored vendor-side, the encrypted reasoning is what a later request
    /// sends back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<ResponsesTextOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ResponsesReasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    /// Groups a conversation's requests on the machines that hold their
    /// prompt cache ([`crate::attribution::prompt_cache_key`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
}

#[derive(Serialize)]
struct ResponsesTextOptions {
    verbosity: &'static str,
}

/// A readable summary is independent of both the level the caller set
/// and whether the encrypted item will be sent back on a later request.
#[derive(Serialize)]
struct ResponsesReasoning {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

impl ResponsesRequest {
    fn summary_refused(&self, error: &ProviderError) -> bool {
        let (body, server_error) = match error {
            ProviderError::HttpError {
                status: 400 | 403 | 422,
                body,
            } => (body.as_str(), false),
            _ => match crate::http::server_error_body(error) {
                Some(body) => (body, true),
                None => return false,
            },
        };
        self.summary_diagnostic(&crate::context_length::diagnostic(body), server_error)
    }

    fn summary_diagnostic(&self, error: &Value, server_error: bool) -> bool {
        let Some(reasoning) = self.reasoning.as_ref().filter(|r| r.summary.is_some()) else {
            return false;
        };
        if crate::context_length::refused(error) {
            return false;
        }
        // Dropping the entire object is safe only if we added it solely
        // for the summary. A caller's effort must survive the correction.
        let summary_only = reasoning.effort.is_none();
        let param = error["param"].as_str().unwrap_or_default();
        match param {
            "reasoning.summary" | "summary" | "reasoning" | "" => {}
            _ => return false,
        }
        // Structured validation errors often echo the input. Only a path
        // in the request controls can identify the setting we can change.
        if let Some(errors) = error["detail"].as_array() {
            return errors.iter().any(|e| {
                e["loc"].as_array().is_some_and(|path| {
                    let path = match path.as_slice() {
                        [prefix, rest @ ..] if prefix == "body" => rest,
                        _ => path.as_slice(),
                    };
                    match path {
                        [parent, field] => parent == "reasoning" && field == "summary",
                        [field] => {
                            field == "reasoning.summary" || (summary_only && field == "reasoning")
                        }
                        _ => false,
                    }
                })
            });
        }
        let text = error["message"]
            .as_str()
            .or_else(|| error["detail"].as_str())
            .or_else(|| error.as_str())
            .unwrap_or_default();
        let text = crate::context_length::without_input(text).to_ascii_lowercase();
        // Some proxies put a validator's diagnostic in the message,
        // including the parent and child keys as separate quoted words.
        let names = |key: &str| {
            text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|word| word == key)
        };
        // An earlier reasoning item also has a summary, and changing the
        // request option cannot repair a complaint about that item. The
        // option's own path is never an item's. A validator also says
        // "input" of any value it was given, so only a place in the
        // conversation tells the two apart.
        if param != "reasoning.summary" && names_an_input_item(&text) {
            return false;
        }
        if !server_error && matches!(param, "reasoning.summary" | "summary") {
            return true;
        }
        // A server failure must explicitly reject the field. Merely
        // mentioning it must not disable summaries on later requests.
        let rejected = [
            "unsupported",
            "not supported",
            "unknown",
            "unrecognized",
            "unrecognised",
            "unexpected",
            "invalid",
            "extra_forbidden",
            "not permitted",
            "not allowed",
        ]
        .iter()
        .any(|phrase| text.contains(phrase));
        if server_error {
            return rejected
                && (text.contains("reasoning.summary")
                    || matches!(param, "reasoning.summary" | "summary")
                    || (param == "reasoning" && names("summary")));
        }
        if text.contains("reasoning summaries")
            || text.contains("summaries of reasoning")
            || names("reasoning_summary")
        {
            return true;
        }
        let summary = names("summary");
        let parent = summary_only
            && (param == "reasoning" || names("reasoning"))
            && !names("effort")
            && !text.contains("reasoning.encrypted_content");
        if summary
            && (text.contains("reasoning.summary")
                || text.contains("reasoning summary")
                || text.contains("summary of reasoning"))
        {
            return true;
        }
        (summary || parent) && rejected
    }
}

/// Whether a lower-case diagnostic places its complaint in the conversation
/// sent, as `input[0].summary`, `('body', 'input', 0)`, "input item 2" and
/// "previous input" do and "Invalid input" does not.
fn names_an_input_item(text: &str) -> bool {
    let words: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .collect();
    let holds_items = |word| matches!(word, "input" | "item" | "items" | "messages");
    words.windows(2).any(|pair| {
        let [first, second] = [pair[0], pair[1]];
        (holds_items(first)
            && (second.bytes().all(|byte| byte.is_ascii_digit())
                || matches!(second, "item" | "items")))
            || (matches!(first, "previous" | "earlier" | "prior") && holds_items(second))
    })
}

/// A tool definition in the Responses format — flattened, not nested under a
/// `function` object as Chat Completions has it.
#[derive(Serialize)]
struct ResponsesTool {
    #[serde(rename = "type")]
    tool_type: &'static str,
    name: String,
    description: String,
    parameters: Value,
    /// Always `false`. The Responses API treats a function whose `strict`
    /// is omitted as strict, and a strict function makes the model fill in
    /// every property: an optional argument arrives with an invented value,
    /// and of two arguments that exclude one another both arrive. Swage's
    /// schemas mark what is optional with `required`, and the tool's own
    /// validation is the authority on what a call may combine.
    strict: bool,
}

/// One item of the request `input` list.
#[derive(Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseItem {
    Message {
        role: &'static str,
        content: Vec<ResponseContentPart>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        /// Arguments as a JSON string, as the API round-trips them.
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: FunctionOutput,
    },
    /// A reasoning item the model returned earlier, sent back without its
    /// id: with nothing stored vendor-side the id names nothing, and the
    /// encrypted content carries the reasoning.
    ///
    /// Reasoning a step supplied goes as a reasoning item of its own, its
    /// text a `reasoning_text` part of `content`.
    Reasoning {
        summary: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Value>,
    },
}

/// A function call's output: its text, or, where its result carries images,
/// the text followed by an `input_image` part for each.
#[derive(Serialize, Debug)]
#[serde(untagged)]
enum FunctionOutput {
    Text(String),
    Parts(Vec<ResponseContentPart>),
}

impl FunctionOutput {
    fn of(content: &str, images: &[swage_core::ToolResultImage]) -> Self {
        let carried: Vec<ResponseContentPart> = images
            .iter()
            .filter_map(swage_core::ToolResultImage::data_url)
            .map(|image_url| ResponseContentPart::InputImage { image_url })
            .collect();
        if carried.is_empty() {
            return Self::Text(content.to_owned());
        }
        let mut parts = vec![ResponseContentPart::InputText {
            text: content.to_owned(),
        }];
        parts.extend(carried);
        Self::Parts(parts)
    }
}

#[derive(Serialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseContentPart {
    InputText { text: String },
    InputImage { image_url: String },
    OutputText { text: String },
}

// ---------------------------------------------------------------------------
// Response wire types
// ---------------------------------------------------------------------------

/// Top-level response from POST /responses. Output items are kept as raw
/// values because the API adds item types freely (reasoning, built-in tool
/// calls); unknown kinds must pass through harmlessly rather than fail the
/// whole parse.
#[derive(Deserialize, Debug)]
struct ResponsesResponse {
    #[serde(default, deserialize_with = "crate::openai::upstream_name")]
    provider: Option<String>,
    model: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
    #[serde(default)]
    output: Vec<Value>,
    #[serde(default)]
    usage: Option<ResponsesUsage>,
    #[serde(default)]
    error: Option<Value>,
}

impl ResponsesResponse {
    fn finish_reason(&self, output: &ResponseOutput) -> Result<FinishReason, ProviderError> {
        ResponsesProvider::finish_reason(
            terminal_status(
                self.status.as_deref(),
                &self.output,
                self.incomplete_details.is_some(),
            ),
            self.incomplete_details
                .as_ref()
                .and_then(|details| details.reason.as_deref()),
            !output.calls.is_empty(),
            output.refused,
        )
    }
}

/// An item or the event itself can be the only indication that generation
/// was cut short. A later "completed" envelope cannot undo that evidence.
fn terminal_status<'a>(
    status: Option<&'a str>,
    items: &[Value],
    incomplete: bool,
) -> Option<&'a str> {
    match status {
        Some("failed" | "cancelled" | "in_progress" | "queued") => status,
        _ if incomplete || items.iter().any(|item| item["status"] == "incomplete") => {
            Some("incomplete")
        }
        _ => status,
    }
}

#[derive(Deserialize, Debug)]
struct IncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
struct ResponsesUsage {
    #[serde(default)]
    input_tokens: Option<u32>,
    #[serde(default)]
    output_tokens: Option<u32>,
    #[serde(default)]
    input_tokens_details: Option<ResponsesInputDetails>,
}

/// The part of the input the prompt cache served, and from GPT-5.6 the
/// part written to it, which the API charges for.
#[derive(Deserialize, Debug)]
struct ResponsesInputDetails {
    #[serde(default)]
    cached_tokens: Option<u32>,
    #[serde(flatten)]
    writes: crate::openai::CacheWrites,
}

impl ResponsesUsage {
    fn token_usage(&self) -> swage_core::TokenUsage {
        let usage = swage_core::TokenUsage::reported(self.input_tokens, self.output_tokens);
        match &self.input_tokens_details {
            Some(details) => details.writes.reported(usage, details.cached_tokens),
            None => usage,
        }
    }

    /// The usage a streamed event's `usage` object reports.
    fn from_event(usage: &Value) -> Option<swage_core::TokenUsage> {
        let reported = serde_json::from_value::<Self>(usage.clone())
            .ok()?
            .token_usage();
        (reported != swage_core::TokenUsage::default()).then_some(reported)
    }
}

// ---------------------------------------------------------------------------
// ResponsesProvider
// ---------------------------------------------------------------------------

fn summary_parts(item: &Value) -> impl Iterator<Item = (u64, &str)> {
    item["summary"]
        .as_array()
        .into_iter()
        .filter(|_| item["type"] == "reasoning")
        .flatten()
        .enumerate()
        .filter(|(_, part)| part["type"] == "summary_text")
        .filter_map(|(index, part)| Some((index as u64, part["text"].as_str()?)))
        .filter(|(_, text)| !text.is_empty())
}

pub(crate) fn summary_text(items: &[Value]) -> String {
    items
        .iter()
        .flat_map(summary_parts)
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// What the stream has said of one output item's identity.
#[derive(Default)]
struct OutputItem {
    id: Option<String>,
    /// Its `output_index`, where an event gave one.
    position: Option<u64>,
    /// Where the final output has it, if no event gave it a place.
    listed: Option<u64>,
    /// Its number in the order that the items were first met.
    met: u64,
    open: bool,
}

impl OutputItem {
    fn place(&self) -> Option<u64> {
        self.position.or(self.listed)
    }
}

/// The reply's items, each under a number of its own. Some servers leave out
/// an item's id or its place, so an item can be known by either alone. Its
/// number is its place where that was given first and is free, and is never
/// taken for one: an event can still say where the item is. What is known by
/// an id and what is known by a place are kept apart until an event, or the
/// reply's final output, gives the two together. That two accounts are alike
/// does not make them one, as a reply can make the same call twice. Nor does
/// an item's number say where it stands among the others: `order` does.
#[derive(Default)]
struct OutputPositions {
    items: BTreeMap<u64, OutputItem>,
    by_id: BTreeMap<String, u64>,
    by_position: BTreeMap<u64, u64>,
    next: u64,
    next_met: u64,
    /// Places that hold something the stream told of by its place alone, and
    /// that is no call.
    elsewhere: std::collections::BTreeSet<u64>,
    /// An item's id or place became known.
    learned: bool,
    /// Items found to be another, each with the one it is now part of.
    merged: Vec<(u64, u64)>,
}

impl OutputPositions {
    /// The id an event gives its item, which can stand beside the item, in
    /// it or in both. An empty one says nothing.
    fn item_id(payload: &Value) -> Result<Option<&str>, String> {
        let said = |id: &Value| id.as_str().is_some_and(|id| !id.is_empty());
        let (beside, inside) = (&payload["item_id"], &payload["item"]["id"]);
        if said(beside) && said(inside) && beside != inside {
            return Err(format!(
                "Responses stream gave one item two ids, {beside} and {inside}"
            ));
        }
        Ok(if said(beside) { beside } else { inside }
            .as_str()
            .filter(|id| !id.is_empty()))
    }

    fn is_unnamed(&self, key: u64) -> bool {
        self.items.get(&key).is_none_or(|item| item.id.is_none())
    }

    /// Where an item is, in the words of the stream.
    fn label(&self, key: u64) -> String {
        match self.items.get(&key) {
            Some(OutputItem {
                position: Some(position),
                ..
            }) => format!("at index {position}"),
            Some(OutputItem { id: Some(id), .. }) => format!("for item '{id}'"),
            _ => "without a place".to_owned(),
        }
    }

    fn any_unnamed(&self) -> bool {
        self.items.values().any(|item| item.id.is_none())
    }

    fn has_place(&self, key: u64) -> bool {
        self.items
            .get(&key)
            .is_some_and(|item| item.position.is_some())
    }

    /// Whether two items can still turn out to be one: each lacks what the
    /// other is known by. Two that are known by nothing were met apart.
    fn may_be_one(&self, one: u64, other: u64) -> bool {
        let (Some(a), Some(b)) = (self.items.get(&one), self.items.get(&other)) else {
            return false;
        };
        let ids = (a.id.is_some(), b.id.is_some());
        let places = (a.position.is_some(), b.position.is_some());
        one != other
            && ids != (true, true)
            && places != (true, true)
            && (ids, places) != ((false, false), (false, false))
    }

    /// Make two items one, under the second's number.
    fn unite(&mut self, from: u64, into: u64) {
        let Some(item) = self.items.remove(&from) else {
            return;
        };
        self.learn(into, item.position, item.id.as_deref());
        if let Some(known) = self.items.get_mut(&into) {
            known.open |= item.open;
            known.met = known.met.min(item.met);
        }
        self.merged.push((from, into));
    }

    fn add(&mut self, position: Option<u64>, id: Option<&str>) -> u64 {
        let key = position
            .filter(|place| !self.items.contains_key(place))
            .unwrap_or(self.next);
        self.next = self.next.max(key.saturating_add(1));
        let met = self.next_met;
        self.next_met = met.saturating_add(1);
        let item = OutputItem {
            met,
            ..Default::default()
        };
        self.items.insert(key, item);
        self.learn(key, position, id);
        key
    }

    /// Where each item stands in the reply, no two at one place. One whose
    /// place is not known yet is given the first that is free and that it can
    /// have: it can turn out to be at any, but one that is not `movable` is
    /// taken to come after all that were met before it.
    fn order(&self, movable: impl Fn(u64) -> bool) -> BTreeMap<u64, u64> {
        let mut order: BTreeMap<u64, u64> = self
            .items
            .iter()
            .filter_map(|(&key, item)| Some((key, item.place()?)))
            .collect();
        let mut taken: std::collections::BTreeSet<u64> =
            order.values().chain(&self.elsewhere).copied().collect();
        let mut unplaced: Vec<(u64, u64)> = self
            .items
            .iter()
            .filter(|(_, item)| item.place().is_none())
            .map(|(&key, item)| (item.met, key))
            .collect();
        unplaced.sort_unstable();
        for (met, key) in unplaced {
            let before = self.items.values().filter(|item| item.met < met);
            let first = before
                .filter_map(OutputItem::place)
                .max()
                .filter(|_| !movable(key))
                .map_or(0, |last| last.saturating_add(1));
            let place = (first..=u64::MAX)
                .find(|place| !taken.contains(place))
                .unwrap_or(u64::MAX);
            taken.insert(place);
            order.insert(key, place);
        }
        order
    }

    /// Place the items of the final output that no event gave a place, each
    /// after the one listed before it. The output can leave items out, so
    /// where it has an item is its place only if the stream does not differ.
    fn place_listed(&mut self, output: impl IntoIterator<Item = (usize, u64)>) {
        let output: Vec<(u64, u64)> = output
            .into_iter()
            .map(|(at, key)| (at as u64, key))
            .collect();
        let mut taken: std::collections::BTreeSet<u64> = self
            .by_position
            .keys()
            .chain(&self.elsewhere)
            .copied()
            .collect();
        let mut first = 0;
        for (nth, &(at, key)) in output.iter().enumerate() {
            let place_of = |key: &u64| self.items.get(key).and_then(OutputItem::place);
            let place = place_of(&key).or_else(|| {
                let end = output[nth..]
                    .iter()
                    .find_map(|(_, key)| place_of(key))
                    .unwrap_or(u64::MAX);
                let free = |place: &u64| !taken.contains(place);
                Some(at)
                    .filter(|at| (first..end).contains(at) && free(at))
                    .or_else(|| (first..end).find(free))
            });
            let Some(place) = place else {
                continue;
            };
            first = first.max(place.saturating_add(1));
            taken.insert(place);
            if let Some(item) = self.items.get_mut(&key) {
                item.listed = Some(place);
            }
        }
    }

    fn learn(&mut self, key: u64, position: Option<u64>, id: Option<&str>) {
        let item = self.items.entry(key).or_default();
        self.learned |= position.is_some() || id.is_some();
        if let Some(position) = position {
            item.position = Some(position);
            self.by_position.insert(position, key);
            self.next = self.next.max(position.saturating_add(1));
        }
        if let Some(id) = id {
            item.id = Some(id.to_owned());
            self.by_id.insert(id.to_owned(), key);
        }
    }

    /// The item with this id at this place.
    fn bind(
        &mut self,
        position: u64,
        id: &str,
        tools: Option<&crate::provider::ToolBlocks>,
    ) -> Result<u64, String> {
        let there = self.by_position.get(&position).copied();
        let Some(&named) = self.by_id.get(id) else {
            let Some(there) = there else {
                return Ok(self.add(Some(position), Some(id)));
            };
            self.check_free(there, position, id)?;
            self.learn(there, None, Some(id));
            return Ok(there);
        };
        if let Some(previous) = self.items.get(&named).and_then(|item| item.position)
            && previous != position
        {
            return Err(format!(
                "Responses stream moved item '{id}' from output_index {previous} to {position}"
            ));
        }
        let Some(there) = there.filter(|there| *there != named) else {
            self.learn(named, Some(position), None);
            return Ok(named);
        };
        self.check_free(there, position, id)?;
        let sent = |key| tools.is_some_and(|tools| tools.emitted(key).is_some());
        if sent(named) && sent(there) {
            return Err(format!(
                "Responses stream gave one call as two, item '{id}' and the one at output_index {position}"
            ));
        }
        // Keep the one already sent, or else the one already shown by name.
        let shown = |key| {
            tools
                .and_then(|tools| tools.slot_identity(key))
                .is_some_and(|(_, name)| !name.is_empty())
        };
        let (from, into) = if sent(there) || (!sent(named) && shown(there) && !shown(named)) {
            (named, there)
        } else {
            (there, named)
        };
        self.unite(from, into);
        Ok(into)
    }

    /// Text and the like can come with a place alone, and no item is told of.
    fn note_elsewhere(&mut self, payload: &Value) {
        if let Some(place) = payload["output_index"].as_u64()
            && !self.by_position.contains_key(&place)
        {
            self.learned |= self.elsewhere.insert(place);
        }
    }

    fn check_free(&self, key: u64, position: u64, id: &str) -> Result<(), String> {
        match self.items.get(&key).and_then(|item| item.id.as_deref()) {
            Some(previous) if previous != id => Err(format!(
                "Responses stream reused output_index {position} for item '{id}' (was '{previous}')"
            )),
            _ => Ok(()),
        }
    }

    fn match_closed_function_call(
        item: &Value,
        tools: &crate::provider::ToolBlocks,
        candidates: &[u64],
    ) -> Result<Option<u64>, String> {
        if candidates.is_empty() {
            return Ok(None);
        }
        let parsed = ResponsesProvider::parse_function_call_item(item).ok();
        let exact: Vec<u64> = parsed
            .as_ref()
            .map(|call| {
                candidates
                    .iter()
                    .copied()
                    .filter(|&idx| tools.emitted(idx) == Some(call))
                    .collect()
            })
            .unwrap_or_default();
        match exact.as_slice() {
            [only] => Ok(Some(*only)),
            [_, _, ..] => Err(
                "Responses output_item.done omitted output_index while multiple closed calls matched"
                    .to_owned(),
            ),
            [] => match Self::with_call_id(item, tools, candidates).as_slice() {
                [only] => Ok(Some(*only)),
                [_, _, ..] => Err(format!(
                    "Responses output_item.done omitted output_index while multiple closed calls shared call_id {}",
                    item["call_id"]
                )),
                [] => Ok(None),
            },
        }
    }

    fn with_call_id(
        item: &Value,
        tools: &crate::provider::ToolBlocks,
        candidates: &[u64],
    ) -> Vec<u64> {
        let call_id = item["call_id"].as_str().unwrap_or_default();
        let name = item["name"].as_str().unwrap_or_default();
        let shares = |key: &u64| {
            tools
                .slot_identity(*key)
                .is_some_and(|(known, known_name)| {
                    !call_id.is_empty()
                        && known == call_id
                        && (known_name.is_empty() || name.is_empty() || known_name == name)
                })
        };
        candidates.iter().copied().filter(shares).collect()
    }

    /// A finished item may have been opened under its other name, or under
    /// none. Count that one as finished too where it is plain which it is, so
    /// that an event naming neither is not taken to be of it.
    fn close_opened(
        &mut self,
        key: u64,
        item: &Value,
        tools: Option<&crate::provider::ToolBlocks>,
    ) {
        let is_call = item["type"] == "function_call";
        let opened: Vec<u64> = self
            .items
            .iter()
            .filter(|(other, opened)| opened.open && self.may_be_one(key, **other))
            .map(|(&other, _)| other)
            .filter(|&other| tools.is_none_or(|tools| tools.get(other).is_some() == is_call))
            .collect();
        let fitting = match tools.filter(|_| is_call) {
            Some(tools) => {
                let shared = Self::with_call_id(item, tools, &opened);
                if shared.is_empty() {
                    let unsaid = |key: &u64| {
                        tools
                            .slot_identity(*key)
                            .is_some_and(|(call_id, _)| call_id.is_empty())
                    };
                    opened.into_iter().filter(unsaid).collect()
                } else {
                    shared
                }
            }
            None => opened,
        };
        if let [only] = fitting.as_slice()
            && let Some(item) = self.items.get_mut(only)
        {
            item.open = false;
        }
    }

    fn resolve(
        &mut self,
        payload: &Value,
        opening: bool,
        done: bool,
        tools: Option<&crate::provider::ToolBlocks>,
    ) -> Result<Option<u64>, String> {
        let id = Self::item_id(payload)?;
        let position = payload["output_index"].as_u64();
        let item = if payload["item"].is_object() {
            &payload["item"]
        } else {
            payload
        };
        let key = match (position, id) {
            (Some(position), Some(id)) => self.bind(position, id, tools)?,
            (Some(position), None) => match self.by_position.get(&position) {
                Some(&key) => key,
                None => self.add(Some(position), None),
            },
            (None, Some(id)) => match self.by_id.get(id) {
                Some(&key) => key,
                None => self.add(None, Some(id)),
            },
            (None, None) if opening => self.add(None, None),
            (None, None) => {
                let open: Vec<u64> = self
                    .items
                    .iter()
                    .filter_map(|(&key, item)| item.open.then_some(key))
                    .collect();
                let finished_call = tools
                    .filter(|_| done && payload["item"]["type"].as_str() == Some("function_call"));
                match (open.as_slice(), finished_call) {
                    ([only], _) => *only,
                    ([], None) => self.add(None, None),
                    ([], Some(tools)) => {
                        let closed: Vec<u64> =
                            tools.all_identities().map(|(key, _, _)| key).collect();
                        match Self::match_closed_function_call(item, tools, &closed)? {
                            Some(key) => key,
                            None => self.add(None, None),
                        }
                    }
                    (several, finished_call) => {
                        if !done {
                            return Ok(None);
                        }
                        let shared = finished_call
                            .map(|tools| Self::with_call_id(item, tools, several))
                            .unwrap_or_default();
                        let [only] = shared.as_slice() else {
                            return Err(
                                "Responses output_item.done omitted output_index and item_id while multiple items were open"
                                    .to_owned(),
                            );
                        };
                        *only
                    }
                }
            }
        };
        if let Some(item) = self.items.get_mut(&key) {
            item.open = !done;
        }
        if done {
            self.close_opened(key, item, tools);
        }
        Ok(Some(key))
    }

    /// The item at this place in the reply's final output. One whose place
    /// the stream left out is taken to be where it was first met, for want of
    /// anything better.
    fn listed_at(&self, index: u64) -> Option<u64> {
        self.by_position.get(&index).copied().or_else(|| {
            self.items
                .get(&index)
                .is_some_and(|item| item.position.is_none())
                .then_some(index)
        })
    }

    fn final_item(&mut self, index: u64, item: &Value) -> u64 {
        let id = item["id"].as_str().filter(|id| !id.is_empty());
        if let Some(&key) = id.and_then(|id| self.by_id.get(id)) {
            return key;
        }
        match self.listed_at(index) {
            Some(key) if id.is_none() || self.is_unnamed(key) => {
                self.learn(key, None, id);
                key
            }
            _ => self.add(None, id),
        }
    }
}

/// Why what the stream says of a call's arguments cannot all be true.
#[derive(Clone, Copy)]
enum ArgsFault {
    /// More of them came after they were finished.
    Extra,
    /// Two accounts of the finished call differ.
    Conflict,
}

/// What the stream has said of one call under its item's id or at its place.
/// A server can use either, so both can be of one call, and nothing tells
/// until an event gives the two together.
#[derive(Clone, Default)]
struct StreamedArgs {
    /// Fragments, each with its number in the order of everything said.
    deltas: Vec<(u64, String)>,
    /// Every different account of the finished arguments, as written and read.
    finished: Vec<(String, Value)>,
    /// The number of the first of those accounts.
    finished_at: Option<u64>,
    call_ids: std::collections::BTreeSet<String>,
    names: std::collections::BTreeSet<String>,
    /// The whole call, as its finished item gave it.
    call: Option<ToolCall>,
    /// What is wrong with all this if it is of one call and complete. Taken
    /// together with what was said the other way it may still be right.
    fault: Option<ArgsFault>,
}

impl StreamedArgs {
    fn has_content(&self) -> bool {
        !self.finished.is_empty() || self.deltas.iter().any(|(_, part)| !part.trim().is_empty())
    }

    fn fragments(&self) -> String {
        self.deltas.iter().map(|(_, part)| part.as_str()).collect()
    }

    /// The finished arguments where they have been given, and otherwise the
    /// fragments so far.
    fn latest(&self) -> String {
        match self.finished.first() {
            Some((raw, _)) => raw.clone(),
            None => self.fragments(),
        }
    }

    fn add(&mut self, seq: u64, fragment: &str) {
        self.deltas.push((seq, fragment.to_owned()));
        self.weigh();
    }

    /// Blank arguments say nothing of what they are, and unreadable ones have
    /// already failed the reply.
    fn finish(&mut self, seq: u64, raw: &str) {
        if let Ok(read) = serde_json::from_str(raw) {
            self.note_account(seq, raw.to_owned(), read);
            self.weigh();
        }
    }

    fn finish_as(&mut self, seq: u64, call: &ToolCall) {
        self.note_account(seq, call.arguments.to_string(), call.arguments.clone());
        self.call.get_or_insert_with(|| call.clone());
        self.identify(Some(&call.call_id), Some(&call.name));
    }

    fn note_account(&mut self, seq: u64, raw: String, read: Value) {
        self.finished_at = Some(self.finished_at.map_or(seq, |at| at.min(seq)));
        if self.finished.iter().all(|(_, known)| *known != read) {
            self.finished.push((raw, read));
        }
    }

    fn identify(&mut self, call_id: Option<&str>, name: Option<&str>) {
        let given = |said: Option<&str>| said.filter(|said| !said.is_empty()).map(str::to_owned);
        self.call_ids.extend(given(call_id));
        self.names.extend(given(name));
        self.weigh();
    }

    /// Take in what was said of the same call the other way.
    fn absorb(&mut self, other: Self) {
        self.deltas.extend(other.deltas);
        self.deltas.sort_by_key(|(seq, _)| *seq);
        if let Some(seq) = other.finished_at {
            for (raw, read) in other.finished {
                self.note_account(seq, raw, read);
            }
        }
        self.call_ids.extend(other.call_ids);
        self.names.extend(other.names);
        self.call = self.call.take().or(other.call);
        self.weigh();
    }

    /// Fragments that do not make a whole are only progress, which the
    /// finished arguments replace, but none can come after those.
    fn weigh(&mut self) {
        let extra = self.finished_at.is_some_and(|at| {
            let mut later = self.deltas.iter().rev().take_while(|(seq, _)| *seq > at);
            later.any(|(_, part)| !part.trim().is_empty())
        });
        let differs = || {
            self.finished.first().is_some_and(|(_, finished)| {
                serde_json::from_str::<Value>(&self.fragments())
                    .is_ok_and(|whole| whole != *finished)
            })
        };
        self.fault = if extra {
            Some(ArgsFault::Extra)
        } else if self.finished.len() > 1
            || self.call_ids.len() > 1
            || self.names.len() > 1
            || differs()
        {
            Some(ArgsFault::Conflict)
        } else {
            None
        };
    }

    /// Whether the fragments are all of the arguments, if there are any.
    fn in_full(&self) -> bool {
        let fragments = self.fragments();
        fragments.trim().is_empty() || serde_json::from_str::<Value>(&fragments).is_ok()
    }

    /// Whether the fragments are in this text, in their order.
    fn written_in(&self, text: &str) -> bool {
        let mut left = text;
        self.deltas.iter().all(|(_, part)| {
            let rest = left.find(part.as_str()).map(|at| &left[at + part.len()..]);
            left = rest.unwrap_or_default();
            rest.is_some()
        })
    }

    /// Whether nothing else said of the call can make this right. Fragments
    /// that are wrong as they are can still have others between them.
    fn refuted(&self) -> bool {
        matches!(self.fault, Some(ArgsFault::Extra))
            || self.finished.len() > 1
            || self.call_ids.len() > 1
            || self.names.len() > 1
    }

    fn fits(&self, other: &Self) -> bool {
        let mut both = self.clone();
        both.absorb(other.clone());
        both.fault.is_none()
    }

    /// One of `these` that is wrong by itself and would stay so however the
    /// two sides were paired. Each of `those` can be paired only once, so two
    /// that need the same one cannot both be right.
    fn beyond_pairing<'a, K: Copy, O>(
        these: &[(K, &'a Self)],
        those: &[(O, &Self)],
    ) -> Option<(K, &'a Self)> {
        let wrong: Vec<_> = these
            .iter()
            .filter(|(_, args)| args.fault.is_some())
            .collect();
        let options: Vec<Vec<usize>> = wrong
            .iter()
            .map(|(_, args)| {
                (0..those.len())
                    .filter(|&option| args.fits(those[option].1))
                    .collect()
            })
            .collect();
        let paired = pair_up(&options, those.len());
        (0..wrong.len())
            .find(|&one| !paired.contains(&Some(one)))
            .map(|one| *wrong[one])
    }
}

/// Give as many as can be each an option of its own. Tells whose each option
/// became.
fn pair_up(options: &[Vec<usize>], count: usize) -> Vec<Option<usize>> {
    fn pair(
        one: usize,
        options: &[Vec<usize>],
        tried: &mut [bool],
        paired: &mut [Option<usize>],
    ) -> bool {
        for &option in &options[one] {
            if !std::mem::replace(&mut tried[option], true)
                && paired[option].is_none_or(|other| pair(other, options, tried, paired))
            {
                paired[option] = Some(one);
                return true;
            }
        }
        false
    }
    let mut paired = vec![None; count];
    for one in 0..options.len() {
        pair(one, options, &mut vec![false; count], &mut paired);
    }
    paired
}

/// `pair_up`, with the first options going to the first wherever that leaves
/// as many paired. Tells which option each has.
fn pair_in_order(mut options: Vec<Vec<usize>>, count: usize) -> Vec<Option<usize>> {
    let paired = |options: &[Vec<usize>]| pair_up(options, count).into_iter().flatten().count();
    let most = paired(&options);
    for one in 0..options.len() {
        for option in std::mem::take(&mut options[one]) {
            let mut settled = options.clone();
            for later in &mut settled[one..] {
                later.retain(|other| *other != option);
            }
            settled[one] = vec![option];
            if paired(&settled) == most {
                options = settled;
                break;
            }
        }
    }
    options
        .into_iter()
        .map(|option| option.first().copied())
        .collect()
}

/// What something left at a reply's end can be part of.
struct Joined {
    /// The other part.
    with: u64,
    /// The call that the two then make, by the number that stands for it. None
    /// if the other part is a call already given out.
    makes: Option<(u64, ToolCall)>,
}

/// Everything left that has to be part of a call, with what it can be joined to.
type Joins = BTreeMap<u64, Vec<Joined>>;

/// Join everything left to something, each to one other at most, without making
/// the call of the number `barred`. Gives the joins made, by their number in
/// the list of the one joined.
fn join_all(
    joins: &Joins,
    used: &std::collections::BTreeSet<u64>,
    barred: Option<u64>,
    tries: &mut u32,
) -> Option<Vec<(u64, usize)>> {
    *tries = tries.checked_sub(1)?;
    let left: Vec<(u64, Vec<usize>)> = joins
        .iter()
        .filter(|(one, _)| !used.contains(one))
        .map(|(&one, joins)| {
            let free = |&at: &usize| {
                let Joined { with, makes } = &joins[at];
                !used.contains(with)
                    && (barred.is_none() || makes.as_ref().map(|(number, _)| *number) != barred)
            };
            (one, (0..joins.len()).filter(free).collect())
        })
        .collect();
    // Those with the fewest ways come first.
    let Some((one, ways)) = left.iter().min_by_key(|(_, ways)| ways.len()) else {
        return Some(Vec::new());
    };
    // Each needs another to itself.
    let others: std::collections::BTreeSet<u64> = left
        .iter()
        .flat_map(|(one, ways)| ways.iter().map(|&at| joins[one][at].with))
        .collect();
    let others: Vec<u64> = others.into_iter().collect();
    let options: Vec<Vec<usize>> = left
        .iter()
        .map(|(one, ways)| {
            let found = ways
                .iter()
                .map(|&at| others.binary_search(&joins[one][at].with));
            found.filter_map(Result::ok).collect()
        })
        .collect();
    if pair_up(&options, others.len())
        .into_iter()
        .flatten()
        .count()
        < left.len()
    {
        return None;
    }
    ways.iter().find_map(|&at| {
        let mut used = used.clone();
        used.extend([*one, joins[one][at].with]);
        let mut made = join_all(joins, &used, barred, tries)?;
        made.push((*one, at));
        Some(made)
    })
}

/// Whether every other way to join everything makes the same calls. One that
/// does not makes a call that this way does not, or leaves one out.
fn only_way(joins: &Joins, made: &[(u64, usize)], tries: &mut u32) -> bool {
    let calls: BTreeMap<u64, &ToolCall> = made
        .iter()
        .filter_map(|(one, at)| joins[one][*at].makes.as_ref())
        .map(|(number, call)| (*number, call))
        .collect();
    let others = joins.iter().flat_map(|(&one, joins)| {
        let different = joins.iter().filter(|join| {
            let makes = join.makes.as_ref();
            makes.is_some_and(|(number, call)| calls.get(number) != Some(&call))
        });
        different.map(move |join| [one, join.with].into())
    });
    let mut can_be = |used, barred| join_all(joins, &used, barred, tries).is_some();
    let other = others.into_iter().any(|used| can_be(used, None))
        || calls
            .keys()
            .any(|&call| can_be(Default::default(), Some(call)));
    !other && *tries > 0
}

/// How what is left at a reply's end is joined.
#[derive(Default)]
struct Way {
    /// Pairs that make a call.
    made: Vec<(u64, u64)>,
    /// Parts of calls already given out.
    sent: Vec<u64>,
    /// Fragments have to make the call's arguments in full. Otherwise they can
    /// be progress that its finished arguments replaced.
    in_full: bool,
}

/// How often a search for what belongs together can go on before the reply is
/// taken to be unclear.
const TRIES: u32 = 10_000;

/// How closely the final output has to agree with the stream.
#[derive(Clone, Copy)]
struct Fit {
    /// The fragments of each call's arguments are all there. Where pieces can
    /// be left out, that goes only for the calls that are given one.
    whole: bool,
    /// The places the stream gave are those of the listings.
    in_line: bool,
    /// The output can leave out a call of which there is only a piece.
    leave_pieces: bool,
    /// The output can leave out a call already given out.
    leave_sent: bool,
}

/// A call in the final output, and the items it was in the stream.
struct Listed<'a> {
    at: usize,
    id: Option<&'a str>,
    call: Option<ToolCall>,
    /// Its arguments as written.
    text: &'a str,
    /// What the output and those items say of it, taken together.
    said: StreamedArgs,
    items: Vec<u64>,
}

impl Listed<'_> {
    fn take(&mut self, item: u64, args: &BTreeMap<u64, StreamedArgs>) {
        self.items.push(item);
        if let Some(said) = args.get(&item) {
            self.said.absorb(said.clone());
        }
    }
}

/// One output item can have several summary parts. A part's deltas are
/// fragments of one paragraph, while each new part starts a fresh passage.
#[derive(Default)]
struct SeenOutput {
    tools: crate::provider::ToolBlocks,
    /// What was said of each call, under the number of its item.
    args: BTreeMap<u64, StreamedArgs>,
    /// Arguments that were not shown as they came, since the item they were
    /// for had only an id while others had only a place.
    unshown: BTreeMap<u64, String>,
    next_delta_seq: u64,
    /// Observed Responses item type per output index, to reject type changes.
    item_types: BTreeMap<u64, String>,
    tool_call: bool,
    refused: bool,
    incomplete: bool,
    /// Why a call's finished arguments cannot be read. The reply's end
    /// reports it, unless the output limit turns out to have cut them off.
    unreadable: Option<String>,
    error: Option<Value>,
    positions: OutputPositions,
    /// The calls that the caller knows of, and where it has each.
    told: BTreeMap<u64, u64>,
    /// The stream has nothing more to say of where its items stand.
    ended: bool,
    summaries: std::collections::BTreeSet<(u64, u64)>,
    current_part: BTreeMap<u64, u64>,
}

impl SeenOutput {
    fn calls_closed(&self) -> bool {
        self.refused || self.incomplete || self.unreadable.is_some()
    }

    /// Note finished arguments that cannot be read, by the parser the call's
    /// item is read with. Nothing can follow them:
    /// their fragments are only progress, which this event replaces, so those
    /// are not judged. Some servers leave the event empty and give the
    /// arguments with the item.
    fn note_finished(&mut self, arguments: &str) {
        if !arguments.trim().is_empty()
            && let Err(error) = serde_json::from_str::<Value>(arguments)
        {
            self.unreadable
                .get_or_insert_with(|| format!("invalid Responses tool arguments: {error}"));
        }
    }

    fn observe_item(&mut self, item: &Value) {
        self.refused |= ResponsesProvider::item_refused(item);
        self.incomplete |= item["status"] == "incomplete";
    }

    fn next_seq(&mut self) -> u64 {
        let seq = self.next_delta_seq;
        self.next_delta_seq = seq.saturating_add(1);
        seq
    }

    fn fault_at(&self, index: u64, fault: ArgsFault) -> String {
        let name = self.tools.slot_identity(index).map_or("", |(_, name)| name);
        let at = self.positions.label(index);
        match fault {
            ArgsFault::Extra => format!(
                "Responses stream sent extra tool arguments for '{name}' {at} after they were finished"
            ),
            ArgsFault::Conflict => {
                format!("Responses stream confirmed conflicting arguments for '{name}' {at}")
            }
        }
    }

    /// The item an event is of. An event that gives both an id and a place can
    /// bring together what was said under each.
    fn place(&mut self, payload: &Value, opening: bool, done: bool) -> Result<Option<u64>, String> {
        let index = self
            .positions
            .resolve(payload, opening, done, Some(&self.tools))?;
        self.merge()?;
        Ok(index)
    }

    /// Take an event at its word where it gives both an id and a place. Any
    /// kind of event can, and none may contradict what another said of them.
    fn identify(&mut self, payload: &Value) -> Result<(), String> {
        let id = OutputPositions::item_id(payload)?;
        if let (Some(index), Some(id)) = (payload["output_index"].as_u64(), id) {
            self.positions.bind(index, id, Some(&self.tools))?;
            self.merge()?;
        }
        Ok(())
    }

    /// Bring together what was said of items found to be one.
    fn merge(&mut self) -> Result<(), String> {
        for (from, into) in std::mem::take(&mut self.positions.merged) {
            if let Some(kind) = self.item_types.remove(&from) {
                let known = self.item_types.entry(into).or_insert_with(|| kind.clone());
                if *known != kind {
                    return Err(format!(
                        "Responses stream changed item type {} from '{known}' to '{kind}'",
                        self.positions.label(into)
                    ));
                }
            }
            if let Some(part) = self.current_part.remove(&from) {
                self.current_part.entry(into).or_insert(part);
            }
            let parts: Vec<u64> = self
                .summaries
                .range((from, 0)..=(from, u64::MAX))
                .map(|(_, part)| *part)
                .collect();
            self.summaries
                .extend(parts.into_iter().map(|part| (into, part)));
            if let Some(text) = self.unshown.remove(&from) {
                self.unshown.entry(into).or_default().push_str(&text);
            }
            let other = self.tools.remove(from);
            if let Some(said) = self.args.remove(&from) {
                self.args.entry(into).or_default().absorb(said);
            }
            let args = self.args.get(&into);
            if self.tools.emitted(into).is_some() {
                if let Some(fault) = args.and_then(|args| args.fault) {
                    return Err(self.fault_at(into, fault));
                }
            } else if let Some(crate::provider::BlockSlot::Pending(other)) = other
                && let Some(call) = self.tools.pending(into)
            {
                if call.call_id.is_empty() {
                    call.call_id = other.call_id;
                }
                if call.name.is_empty() {
                    call.name = other.name;
                }
                if let Some(args) = args {
                    call.arguments = args.latest();
                }
            }
        }
        Ok(())
    }

    fn finish_item(&mut self, index: u64, call: &ToolCall) {
        let seq = self.next_seq();
        let args = self.args.entry(index).or_default();
        args.finish_as(seq, call);
        if let Some(pending) = self.tools.pending(index) {
            pending.call_id.clone_from(&call.call_id);
            pending.name.clone_from(&call.name);
            pending.arguments = args.latest();
        }
    }

    /// The call, if all of it is known.
    fn whole(&self, index: u64) -> Option<ToolCall> {
        match self.tools.get(index)? {
            crate::provider::BlockSlot::Emitted(call) => Some(call.clone()),
            crate::provider::BlockSlot::Pending(call) => self
                .args
                .get(&index)
                .and_then(|args| args.call.clone())
                .or_else(|| {
                    crate::provider::complete_object(&call.call_id, &call.name, &call.arguments)
                }),
        }
    }

    /// Give a call out. That finishes it, and what was said of it is kept, as
    /// more can turn out to have been of the same call.
    fn send(&mut self, index: u64, call: ToolCall) -> StreamChunk {
        self.tool_call = true;
        let seq = self.next_seq();
        self.args.entry(index).or_default().finish_as(seq, &call);
        let order = self.order();
        let mut before: Vec<u64> = self.tools.all_identities().map(|(key, _, _)| key).collect();
        before.retain(|key| order.get(key) < order.get(&index));
        before.sort_by_key(|key| order.get(key));
        let sent = self.tools.finished_after(index, call, &before);
        let listed: &[(u64, String)] = match &sent {
            StreamChunk::ToolUseAt { earlier, .. } => earlier,
            _ => &[],
        };
        for key in listed.iter().map(|(key, _)| *key).chain([index]) {
            self.told.entry(key).or_insert(key);
        }
        sent
    }

    /// Where each item stands, as far as is known. A call given out is past
    /// waiting to hear of its place, and at the end so is every other.
    fn order(&self) -> BTreeMap<u64, u64> {
        self.positions
            .order(|key| !self.ended && self.tools.emitted(key).is_none())
    }

    /// Whether this call may yet turn out to be before one that it was met
    /// after, as a place before that one is still free.
    fn order_open(&self, index: u64) -> bool {
        if self.ended || self.positions.has_place(index) {
            return false;
        }
        let movable = |key| self.tools.emitted(key).is_none();
        let first = self.positions.order(movable);
        let last = self.positions.order(|key| key != index && movable(key));
        let calls = self.tools.all_identities();
        calls
            .filter(|(key, _, _)| *key != index)
            .any(|(key, _, _)| {
                self.positions.has_place(key)
                    && first[&index] < first[&key]
                    && first[&key] < last[&index]
            })
    }

    /// Tell the caller how the calls stand, if any has been given out and it
    /// would have them otherwise.
    fn tell_order(&mut self, chunks: &mut Vec<StreamChunk>) {
        if self.calls_closed() {
            return;
        }
        let order = self.order();
        let mut calls: Vec<swage_core::OrderedCall> = self
            .tools
            .all_identities()
            .map(|(index, _, name)| swage_core::OrderedCall {
                index,
                place: order.get(&index).copied().unwrap_or(index),
                name: name.to_owned(),
            })
            .collect();
        let sent = calls
            .iter()
            .filter(|call| self.tools.emitted(call.index).is_some());
        let Some(last) = sent.map(|call| call.place).max() else {
            return;
        };
        let known = calls.iter().all(|call| match self.told.get(&call.index) {
            Some(place) => *place == call.place,
            None => call.place > last,
        });
        if known && self.told.keys().all(|&key| self.tools.get(key).is_some()) {
            return;
        }
        calls.sort_by_key(|call| call.place);
        self.told = calls.iter().map(|call| (call.index, call.place)).collect();
        let call = |chunk: &StreamChunk| matches!(chunk, StreamChunk::ToolUseAt { .. });
        let at = chunks.iter().position(call).unwrap_or(0);
        chunks.insert(at, StreamChunk::ToolOrder { calls });
    }

    /// What no later event can reconcile in the arguments streamed so far.
    /// What is known by an id alone can turn out to be of an item not met yet
    /// or of one known only by its place, and the other way round, so it is
    /// wrong only if no pairing of the two makes it right.
    fn contradiction(&self) -> Option<String> {
        if self.args.values().all(|args| args.fault.is_none()) {
            return None;
        }
        let (places, named): (Vec<_>, Vec<_>) = self
            .args
            .iter()
            .partition(|(index, _)| self.positions.is_unnamed(**index));
        let (known, ids): (Vec<_>, Vec<_>) = named
            .into_iter()
            .partition(|(index, _)| self.positions.has_place(**index));
        if let Some((&index, args)) = StreamedArgs::beyond_pairing::<_, ()>(&known, &[])
            .or_else(|| StreamedArgs::beyond_pairing(&places, &ids))
            && let Some(fault) = args.fault
        {
            return Some(self.fault_at(index, fault));
        }
        let (index, args) = StreamedArgs::beyond_pairing(&ids, &places)?;
        let id = self.positions.items.get(index)?.id.as_deref()?;
        Some(match args.fault? {
            ArgsFault::Extra => format!(
                "Responses stream sent extra tool arguments for item '{id}' after they were finished"
            ),
            ArgsFault::Conflict => {
                format!("Responses stream confirmed conflicting arguments for item '{id}'")
            }
        })
    }

    /// Whether two items can still turn out to be the same call.
    fn may_be_one(&self, one: u64, other: u64) -> bool {
        let kinds = (self.item_types.get(&one), self.item_types.get(&other));
        self.positions.may_be_one(one, other)
            && !matches!(kinds, (Some(one), Some(other)) if one != other)
    }

    /// The calls already given out that this one may be a second account of.
    fn sent_as(&self, index: u64) -> Vec<u64> {
        self.accounts_of(index)
            .filter(|&other| self.tools.emitted(other).is_some())
            .collect()
    }

    /// What may be other accounts of this call, by the same names.
    fn accounts_of(&self, index: u64) -> impl Iterator<Item = u64> {
        let identity = self.tools.slot_identity(index);
        self.tools
            .all_identities()
            .filter(move |(_, call_id, name)| Some((*call_id, *name)) == identity)
            .map(|(other, _, _)| other)
            .filter(move |&other| self.may_be_one(index, other))
    }

    /// Whether a call is given out, or has only to wait for its place.
    fn given(&self, index: u64) -> bool {
        self.tools.emitted(index).is_some() || self.ready(index).is_some()
    }

    /// Whether arguments said another way may still be part of this call.
    fn may_gain(&self, index: u64) -> bool {
        let nothing = StreamedArgs::default();
        let args = self.args.get(&index).unwrap_or(&nothing);
        args.finished.is_empty()
            && self.args.iter().any(|(&other, said)| {
                self.tools.emitted(other).is_none()
                    && !said.latest().is_empty()
                    && self.may_be_one(index, other)
                    && args.fits(said)
            })
    }

    fn can_be_listed(&self, entry: &Listed, key: u64) -> bool {
        (entry.id.is_none() || self.positions.is_unnamed(key))
            && entry.items.iter().all(|&item| self.may_be_one(item, key))
    }

    fn listed_there(&self, entry: &Listed, key: u64) -> bool {
        self.positions.by_position.get(&(entry.at as u64)) == Some(&key)
    }

    /// Whether an item's place can be that of a listing. The output can leave
    /// items out but not reorder them, so places are at least as far apart as
    /// the listings are.
    fn in_line(&self, listed: &[Listed], at: usize, key: u64) -> bool {
        let place = |key: &u64| self.positions.items.get(key)?.position;
        let Some(here) = place(&key) else {
            return true;
        };
        let index = listed[at].at as u64;
        here >= index
            && listed
                .iter()
                .filter_map(|other| Some((other.at as u64, other.items.iter().find_map(place)?)))
                .filter(|(other, _)| *other != index)
                .all(|(other, there)| {
                    (other < index) == (there < here)
                        && there.abs_diff(here) >= other.abs_diff(index)
                })
    }

    /// The listings that can be of this item, by its own account alone, the
    /// likeliest first.
    fn listings_for(&self, listed: &[Listed], all_there: bool, key: u64) -> Vec<usize> {
        let args = &self.args[&key];
        let free = |at: &usize| self.can_be_listed(&listed[*at], key);
        // Where the stream never said which call the arguments are of, nothing
        // but their place tells.
        let own = (0..listed.len()).filter(free).find(|&at| {
            all_there && args.call_ids.is_empty() && self.listed_there(&listed[at], key)
        });
        let mut fitting: Vec<usize> = own
            .map_or(0..listed.len(), |own| own..own + 1)
            .filter(free)
            .filter(|&at| {
                let mut both = listed[at].said.clone();
                both.absorb(args.clone());
                listed[at].call.is_some() && !both.refuted()
            })
            .collect();
        fitting.sort_by_cached_key(|&at| {
            let entry = &listed[at];
            (
                !args.written_in(entry.text),
                !self.listed_there(entry, key),
                !entry.items.is_empty(),
            )
        });
        fitting
    }

    /// Give each item a listing, so that all said of each call can be true of
    /// it.
    fn fit_listed(
        &self,
        listed: &mut [Listed],
        said: &[(u64, Vec<usize>)],
        fit: Fit,
        tries: &mut u32,
    ) -> bool {
        // What is wrong with a call so far, others of those left may mend.
        let hopeful = listed.iter().enumerate().all(|(at, entry)| {
            entry.said.fault.is_none()
                || (!entry.said.refuted()
                    && said.iter().any(|(key, listings)| {
                        listings.contains(&at) && self.can_be_listed(entry, *key)
                    }))
        });
        let Some(((key, listings), rest)) = said.split_first().filter(|_| hopeful) else {
            let in_full = |entry: &Listed| {
                entry.said.in_full()
                    || (fit.leave_pieces && !entry.items.iter().any(|&item| self.is_piece(item)))
            };
            return hopeful
                && (!fit.whole || listed.iter().all(in_full))
                && self.rest_is_whole(listed, tries);
        };
        let sent = |key: u64| self.tools.emitted(key).is_some();
        for &at in listings {
            let Some(left) = tries.checked_sub(1) else {
                return false;
            };
            *tries = left;
            if fit.in_line && !self.in_line(listed, at, *key) {
                continue;
            }
            let entry = &mut listed[at];
            if !self.can_be_listed(entry, *key)
                || (sent(*key) && entry.items.iter().any(|&item| sent(item)))
            {
                continue;
            }
            let before = entry.said.clone();
            entry.take(*key, &self.args);
            if self.fit_listed(listed, rest, fit, tries) {
                return true;
            }
            listed[at].items.pop();
            listed[at].said = before;
        }
        let can_leave = (fit.leave_pieces && self.is_piece(*key)) || (fit.leave_sent && sent(*key));
        can_leave && self.fit_listed(listed, rest, fit, tries)
    }

    /// Whether all that has no listing is of calls that the output leaves out.
    fn rest_is_whole(&self, listed: &[Listed], tries: &mut u32) -> bool {
        let unlisted = |key: &u64| !listed.iter().any(|entry| entry.items.contains(key));
        self.join_left(&unlisted, tries).is_some()
    }

    /// Whether this is of a call that is not given out, and does not say all
    /// of which call that is.
    fn is_piece(&self, key: u64) -> bool {
        self.tools.emitted(key).is_none()
            && self
                .tools
                .slot_identity(key)
                .is_some_and(|(call_id, name)| call_id.is_empty() || name.is_empty())
    }

    /// Find which items the calls in the final output are. It says of every
    /// call which it is, so it settles them together: an id belongs to its
    /// own item, a call already given out to a listing with its very words,
    /// and arguments still waiting to a listing they can be part of. What
    /// cannot be given such a place fails the reply, unless the output leaves
    /// out its call altogether: one already given out, or one that the rest of
    /// the stream makes whole. Gives the item for each place in the output.
    fn match_listed(
        &mut self,
        output: &[Value],
        kind: &str,
        allow_calls: bool,
    ) -> Result<BTreeMap<usize, u64>, String> {
        let mut listed: Vec<Listed> = Vec::new();
        let mut entries: BTreeMap<usize, usize> = BTreeMap::new();
        for (at, item) in output.iter().enumerate() {
            if item["type"] != "function_call" {
                continue;
            }
            let id = item["id"].as_str().filter(|id| !id.is_empty());
            let again = listed
                .iter()
                .position(|entry| id.is_some() && entry.id == id);
            entries.insert(at, again.unwrap_or(listed.len()));
            if again.is_some() {
                continue;
            }
            let call = ResponsesProvider::parse_function_call_item(item).ok();
            let mut said = StreamedArgs::default();
            if let Some(call) = &call {
                said.finish_as(u64::MAX, call);
            }
            let mut entry = Listed {
                at,
                id,
                call,
                text: item["arguments"].as_str().unwrap_or_default(),
                said,
                items: Vec::new(),
            };
            if let Some(&key) = id.and_then(|id| self.positions.by_id.get(id)) {
                entry.take(key, &self.args);
            }
            listed.push(entry);
        }
        // An output with no call in it tells no more of them than none does.
        if listed.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut left: Vec<u64> = self
            .tools
            .all_identities()
            .map(|(key, _, _)| key)
            .filter(|key| !listed.iter().any(|entry| entry.items.contains(key)))
            .collect();
        // The output can leave items out, which moves those after them.
        let moved = listed
            .iter()
            .filter(|entry| !entry.items.is_empty())
            .filter_map(|entry| Some((entry, self.positions.items.get(&entry.items[0])?.position?)))
            .any(|(entry, position)| position != entry.at as u64);
        let last = self.positions.by_position.keys().next_back();
        let in_place = !moved && last.is_none_or(|last| *last < output.len() as u64);
        // Some are left out if the stream has a call that no listing can be of.
        let all_there = in_place
            && left.iter().all(|&key| {
                self.is_piece(key)
                    || !self.args.contains_key(&key)
                    || !self.listings_for(&listed, false, key).is_empty()
            });
        // Those with something to say, the surest first. A named call that no
        // listing can be of is one that the output leaves out.
        let mut said: Vec<(u64, Vec<usize>)> = left
            .iter()
            .copied()
            .filter(|key| self.args.get(key).is_some_and(StreamedArgs::has_content))
            .map(|key| (key, self.listings_for(&listed, all_there, key)))
            .filter(|(key, listings)| !listings.is_empty() || self.is_piece(*key))
            .collect();
        said.sort_by_key(|(key, _)| {
            let sent = self.tools.emitted(*key).is_some();
            (!sent, self.args[key].finished.is_empty())
        });
        // What was only begun says which call it was, and no more. It has a
        // listing too if everything agrees.
        let mut all = said.clone();
        all.extend(left.iter().filter_map(|&key| {
            let args = self.args.get(&key)?;
            (!args.has_content() && !args.call_ids.is_empty())
                .then(|| (key, self.listings_for(&listed, all_there, key)))
        }));
        // Unless the output leaves it out.
        let mut some = all.clone();
        some.retain(|(key, listings)| !listings.is_empty() || self.has_content(*key));
        let fit = |whole, in_line, leave_pieces, leave_sent| Fit {
            whole,
            in_line,
            leave_pieces,
            leave_sent,
        };
        let found = [
            (&all, fit(true, true, false, false)),
            (&some, fit(true, true, true, false)),
            (&said, fit(true, true, true, false)),
            (&said, fit(false, true, false, false)),
            (&said, fit(false, false, false, false)),
            (&said, fit(false, true, true, true)),
            (&said, fit(false, false, true, true)),
        ]
        .into_iter()
        .any(|(said, fit)| self.fit_listed(&mut listed, said, fit, &mut { TRIES }));
        if !found && allow_calls {
            return Err(format!(
                "Responses {kind} listed no function_call that fits the arguments of each in the stream"
            ));
        }
        left.retain(|key| !listed.iter().any(|entry| entry.items.contains(key)));
        // What was begun can still be found by that alone.
        left.retain(|&key| {
            let args = self.args.get(&key).filter(|args| !args.has_content());
            let found = args.and_then(|args| {
                (0..listed.len())
                    .filter(|&at| {
                        let entry = &listed[at];
                        self.can_be_listed(entry, key)
                            && entry.said.fits(args)
                            && (self.listed_there(entry, key)
                                || entry.said.call_ids.intersection(&args.call_ids).count() > 0
                                || (args.call_ids.is_empty()
                                    && self.positions.has_place(key)
                                    && self.in_line(&listed, at, key)))
                    })
                    .min_by_key(|&at| {
                        (
                            !self.listed_there(&listed[at], key),
                            !self.in_line(&listed, at, key),
                            !listed[at].items.is_empty(),
                        )
                    })
            });
            if let Some(at) = found {
                listed[at].take(key, &self.args);
            }
            found.is_none()
        });
        if allow_calls {
            for key in left {
                let (call_id, name) = self.tools.slot_identity(key).unwrap_or_default();
                let sent = self.tools.emitted(key).is_some();
                let waiting = !sent && self.args.get(&key).is_some_and(StreamedArgs::has_content);
                // A call listed for the first time cannot stand where the
                // stream had another that the output leaves out. Nor can one
                // that is yet to be given out go by the call_id of one that
                // was, and is not listed: that is one call under two names.
                let replaced = listed.iter().any(|entry| {
                    let shares = !call_id.is_empty() && entry.said.call_ids.contains(call_id);
                    let new = entry.items.is_empty();
                    let unsent = entry
                        .items
                        .iter()
                        .all(|&item| self.tools.emitted(item).is_none());
                    (in_place && new && self.listed_there(entry, key))
                        || (shares && sent && unsent)
                        || (shares && waiting && self.can_be_listed(entry, key))
                });
                if replaced {
                    return Err(format!(
                        "Responses {kind} listed another function_call in place of '{name}' {}",
                        self.positions.label(key)
                    ));
                }
            }
        }
        let mut numbers = Vec::new();
        for entry in &listed {
            let sent = |key: &&u64| self.tools.emitted(**key).is_some();
            let first = entry.items.iter().find(sent).or(entry.items.iter().min());
            let Some(&into) = first else {
                numbers.push(self.positions.add(None, entry.id));
                continue;
            };
            self.positions.learn(into, None, entry.id);
            for &from in entry.items.iter().filter(|&&key| key != into) {
                self.positions.unite(from, into);
            }
            self.merge()?;
            numbers.push(into);
        }
        self.positions.place_listed(
            listed
                .iter()
                .map(|entry| entry.at)
                .zip(numbers.iter().copied()),
        );
        Ok(entries
            .into_iter()
            .map(|(at, entry)| (at, numbers[entry]))
            .collect())
    }

    /// Settle what the final output does not list, by the best account left.
    /// A second account of a call already given out is taken to be that call
    /// where nothing else can be meant. So are arguments that do not say which
    /// call they are of, if they are of a call that was: it does not matter
    /// which of the two was told by an id and which by a place. Gives the calls
    /// that had only to wait for their place.
    fn settle_unlisted(
        &mut self,
        listed: &std::collections::BTreeSet<u64>,
    ) -> Result<Vec<StreamChunk>, String> {
        let unbound = || "Responses stream finished with unbound tool arguments".to_owned();
        let left = |seen: &Self| -> Vec<u64> {
            let mut left = seen.tools.pending_indices();
            left.retain(|index| !listed.contains(index));
            left
        };
        let mut given = Vec::new();
        for index in left(self) {
            if let Some(call) = self.ready(index) {
                given.push(self.send(index, call));
            }
        }
        let mut again = BTreeMap::new();
        for index in left(self) {
            if self.whole(index).is_none() {
                continue;
            }
            match self.sent_as(index).as_slice() {
                [] => {}
                [only] if !listed.contains(only) => {
                    if again.insert(*only, index).is_some() {
                        return Err(unbound());
                    }
                }
                _ => return Err(unbound()),
            }
        }
        for (into, from) in again {
            self.positions.unite(from, into);
        }
        self.merge()?;
        let unlisted = |key: &u64| !listed.contains(key);
        let way = self
            .join_left(&unlisted, &mut { TRIES })
            .ok_or_else(unbound)?;
        for (part, call) in self.sent_for(way.sent, way.in_full, &unlisted) {
            self.positions.unite(part, call);
        }
        for (part, call) in way.made {
            self.positions.unite(part, call);
        }
        self.merge()?;
        if left(self)
            .into_iter()
            .any(|key| !self.is_piece(key) && self.may_gain(key))
        {
            return Err(unbound());
        }
        // What was begun and left can be an earlier word of a call given out,
        // and tell where that is.
        let mut begun = left(self);
        begun.retain(|&key| self.whole(key).is_none());
        for (key, call) in self.sent_for(begun, false, &unlisted) {
            self.positions.unite(key, call);
        }
        self.merge()?;
        Ok(given)
    }

    fn has_content(&self, key: u64) -> bool {
        self.args.get(&key).is_some_and(StreamedArgs::has_content)
    }

    /// Find what everything that is left and has no listing is part of, if it is
    /// plain: of a call it makes whole with something else left, or of one
    /// already given out. Nothing is found if it could start different calls.
    fn join_left(&self, unlisted: &dyn Fn(&u64) -> bool, tries: &mut u32) -> Option<Way> {
        let mut left = self.tools.pending_indices();
        left.retain(|key| {
            unlisted(key)
                && !self.given(*key)
                && !self.accounts_of(*key).any(|other| self.given(other))
        });
        let mut given: Vec<u64> = self.args.keys().copied().filter(unlisted).collect();
        given.retain(|&key| self.given(key));
        [true, false]
            .into_iter()
            .find_map(|in_full| {
                let joins = self.joins(&left, &given, in_full);
                let made = join_all(&joins, &Default::default(), None, tries)?;
                Some((in_full, joins, made))
            })
            .filter(|(_, joins, made)| only_way(joins, made, tries))
            .map(|(in_full, joins, made)| {
                let mut way = Way {
                    in_full,
                    ..Default::default()
                };
                for (one, at) in made {
                    let join = &joins[&one][at];
                    match &join.makes {
                        Some((call, _)) if *call == one => way.made.push((join.with, one)),
                        Some(_) => way.made.push((one, join.with)),
                        None => way.sent.push(one),
                    }
                }
                way
            })
    }

    /// What each thing left can be joined to. A call that is whole needs
    /// nothing. Nor does one that names its call and is not all there, if
    /// nothing makes it whole: it can have been begun and given up.
    fn joins(&self, left: &[u64], given: &[u64], in_full: bool) -> Joins {
        let mut all = Joins::new();
        for &one in left.iter().filter(|&&one| self.has_content(one)) {
            let others = left.iter().filter(|&&other| self.may_be_one(one, other));
            let made: Vec<(u64, ToolCall, bool)> = others
                .filter_map(|&other| {
                    let (call, full) = self.made_whole(one, other)?;
                    Some((other, call, full))
                })
                .collect();
            if !self.is_piece(one) && (made.is_empty() || self.whole(one).is_some()) {
                continue;
            }
            let made = made.into_iter().filter(|(.., full)| *full || !in_full);
            let made = made.map(|(other, call, _)| {
                let number = match (self.is_piece(one), self.is_piece(other)) {
                    (true, false) => other,
                    (false, true) => one,
                    _ => one.min(other),
                };
                Joined {
                    with: other,
                    makes: Some((number, call)),
                }
            });
            let given = given
                .iter()
                .filter(|&&call| self.part_of(one, call, in_full));
            let given = given.map(|&call| Joined {
                with: call,
                makes: None,
            });
            all.insert(one, made.chain(given).collect());
        }
        all
    }

    /// Whether this can be part of a call already given out.
    fn part_of(&self, one: u64, call: u64, in_full: bool) -> bool {
        self.may_be_one(one, call) && {
            let mut both = self.args[&call].clone();
            both.absorb(self.args.get(&one).cloned().unwrap_or_default());
            both.fault.is_none() && (!in_full || both.in_full())
        }
    }

    /// The call that what was said in two ways makes, if that is all of it, and
    /// whether any fragments are all of its arguments.
    fn made_whole(&self, one: u64, other: u64) -> Option<(ToolCall, bool)> {
        let mut said = self.args.get(&one).cloned().unwrap_or_default();
        said.absorb(self.args.get(&other)?.clone());
        let (call_id, name) = (said.call_ids.first()?, said.names.first()?);
        crate::provider::complete_object(call_id, name, &said.latest())
            .filter(|_| said.fault.is_none())
            .map(|call| (call, said.in_full()))
    }

    /// Find each of these a call of its own, already given out, that it can be
    /// of. Where there is a choice, the first goes to the first in the reply.
    fn sent_for(
        &self,
        mut these: Vec<u64>,
        in_full: bool,
        unlisted: &dyn Fn(&u64) -> bool,
    ) -> Vec<(u64, u64)> {
        if these.is_empty() {
            return Vec::new();
        }
        let order = self.order();
        these.sort_by_key(|key| order.get(key));
        let mut sent: Vec<u64> = self.args.keys().copied().filter(unlisted).collect();
        sent.retain(|&key| self.given(key) && !these.contains(&key));
        sent.sort_by_key(|key| order.get(key));
        let options = these
            .iter()
            .map(|&key| {
                (0..sent.len())
                    .filter(|&at| self.part_of(key, sent[at], in_full))
                    .collect()
            })
            .collect();
        pair_in_order(options, sent.len())
            .into_iter()
            .zip(these)
            .filter_map(|(at, key)| Some((key, sent[at?])))
            .collect()
    }

    /// A call that is not given out yet, if it is whole and can be no other.
    fn ready(&self, index: u64) -> Option<ToolCall> {
        self.whole(index).filter(|_| {
            self.tools.emitted(index).is_none()
                && self.sent_as(index).is_empty()
                && !self.may_gain(index)
        })
    }

    /// Give out the calls that are whole and can be no others. One that may be
    /// a second account of a call already given out waits until an event or
    /// the final output tells, and so does one that arguments said another way
    /// may still be part of, and one that may yet be told to come before a call
    /// it was met after. Where the arguments still waiting contradict one
    /// another, the reply has failed, and that is all the event gives.
    fn emit_ready(&mut self, focus: Option<u64>, chunks: &mut Vec<StreamChunk>) {
        if self.calls_closed() {
            return;
        }
        if let Some(message) = self.contradiction() {
            *chunks = vec![StreamChunk::Error { message }];
            return;
        }
        for index in focus.into_iter().chain(self.tools.pending_indices()) {
            if let Some(call) = self.ready(index)
                && !self.order_open(index)
            {
                let call = self.send(index, call);
                chunks.push(call);
            }
        }
    }

    /// A call's identity and its arguments need not arrive together.
    /// A done event carries the entire argument string, even if there
    /// were no deltas. Once emitted, the same item can only confirm it;
    /// conflicting or malformed continuations are reported as errors.
    fn tool_progress(&mut self, kind: &str, payload: &Value) -> Vec<StreamChunk> {
        let opening = kind == "response.output_item.added";
        if opening && payload.get("item").is_none() {
            return Vec::new();
        }
        if opening && payload["item"]["type"] != "function_call" {
            let item_type = payload["item"]["type"]
                .as_str()
                .unwrap_or("unknown")
                .to_owned();
            let index = match self.place(payload, true, false) {
                Ok(Some(index)) => index,
                Ok(None) => return Vec::new(),
                Err(message) => return vec![StreamChunk::Error { message }],
            };
            let at = self.positions.label(index);
            if self.tools.get(index).is_some() {
                return vec![StreamChunk::Error {
                    message: format!(
                        "Responses stream changed item type {at} from 'function_call' to '{item_type}'"
                    ),
                }];
            }
            if let Some(prev) = self.item_types.get(&index)
                && *prev != item_type
            {
                return vec![StreamChunk::Error {
                    message: format!(
                        "Responses stream changed item type {at} from '{prev}' to '{item_type}'"
                    ),
                }];
            }
            self.item_types.insert(index, item_type);
            let mut chunks = Vec::new();
            self.emit_ready(None, &mut chunks);
            return chunks;
        }
        let item = if opening { &payload["item"] } else { payload };
        if item["status"] == "incomplete" {
            let _ = self.place(payload, opening, false);
            return Vec::new();
        }
        // Whichever call they turn out to be for, the reply cannot be read.
        if kind == "response.function_call_arguments.done"
            && let Some(args) = payload["arguments"].as_str()
        {
            self.note_finished(args);
        }
        let index = match self.place(payload, opening, false) {
            Ok(Some(index)) => index,
            Ok(None) => {
                // Of an unknown item it can still be malformed.
                if kind == "response.function_call_arguments.delta"
                    && let Some(raw_delta) = payload.get("delta")
                    && !raw_delta.is_null()
                    && !raw_delta.is_string()
                {
                    return vec![StreamChunk::Error {
                        message: "Responses stream sent non-string tool argument delta".to_owned(),
                    }];
                }
                if kind == "response.function_call_arguments.done"
                    && !payload.get("arguments").is_some_and(Value::is_string)
                {
                    return vec![StreamChunk::Error {
                        message: "Responses stream sent non-string arguments in function_call_arguments.done".to_owned(),
                    }];
                }
                return Vec::new();
            }
            Err(message) => return vec![StreamChunk::Error { message }],
        };
        let at = self.positions.label(index);
        if let Some(prev) = self.item_types.get(&index)
            && prev != "function_call"
        {
            return vec![StreamChunk::Error {
                message: format!(
                    "Responses stream changed item type {at} from '{prev}' to 'function_call'"
                ),
            }];
        }
        self.item_types.insert(index, "function_call".to_owned());

        if let Some(emitted) = self.tools.emitted(index).cloned() {
            return Self::check_emitted_continuation(&at, &emitted, kind, payload, item);
        }

        if self.calls_closed() {
            return Vec::new();
        }
        let mut chunks = Vec::new();
        let (name, fragment) = match kind {
            "response.function_call_arguments.delta" => {
                let delta = match payload.get("delta") {
                    Some(Value::String(delta)) => delta.as_str(),
                    Some(Value::Null) | None => "",
                    Some(_) => {
                        return vec![StreamChunk::Error {
                            message: format!(
                                "Responses stream sent non-string tool argument delta {at}"
                            ),
                        }];
                    }
                };
                let seq = self.next_seq();
                let Some(call) = self.tools.pending(index) else {
                    return chunks;
                };
                let args = self.args.entry(index).or_default();
                args.add(seq, delta);
                if args.finished.is_empty() {
                    call.arguments.push_str(delta);
                }
                let mut preview = self.unshown.remove(&index).unwrap_or_default();
                preview.push_str(delta);
                // The call it is for may be shown already, by its place.
                if call.name.is_empty()
                    && !self.positions.is_unnamed(index)
                    && !self.positions.has_place(index)
                    && self.positions.any_unnamed()
                {
                    self.unshown.insert(index, preview);
                    self.emit_ready(None, &mut chunks);
                    return chunks;
                }
                (None, preview)
            }
            _ => {
                if kind == "response.function_call_arguments.done"
                    && !item.get("arguments").is_some_and(Value::is_string)
                {
                    return vec![StreamChunk::Error {
                        message: format!(
                            "Responses stream sent non-string arguments in function_call_arguments.done {at}"
                        ),
                    }];
                }
                if let Some(raw_args) = item.get("arguments")
                    && !raw_args.is_null()
                    && !raw_args.is_string()
                {
                    return vec![StreamChunk::Error {
                        message: format!("Responses stream sent non-string tool arguments {at}"),
                    }];
                }
                let seq = self.next_seq();
                let Some(call) = self.tools.pending(index) else {
                    return chunks;
                };
                let args = self.args.entry(index).or_default();
                if let Some(id) = item["call_id"].as_str().filter(|s| !s.is_empty()) {
                    if !call.call_id.is_empty() && call.call_id != id {
                        return vec![StreamChunk::Error {
                            message: format!(
                                "Responses stream changed call_id {at} from '{}' to '{id}'",
                                call.call_id
                            ),
                        }];
                    }
                    id.clone_into(&mut call.call_id);
                }
                let incoming_name = item["name"].as_str().filter(|s| !s.is_empty());
                if let Some(incoming) = incoming_name
                    && !call.name.is_empty()
                    && call.name != incoming
                {
                    return vec![StreamChunk::Error {
                        message: format!(
                            "Responses stream changed tool name {at} from '{}' to '{incoming}'",
                            call.name
                        ),
                    }];
                }
                let name = incoming_name.filter(|s| *s != call.name);
                if let Some(name) = name {
                    name.clone_into(&mut call.name);
                }
                args.identify(Some(&call.call_id), Some(&call.name));
                let given = item["arguments"].as_str().unwrap_or_default();
                if !opening {
                    args.finish(seq, given);
                }
                // An opening frame can carry a placeholder, or the first of the
                // arguments. Never replace with those what arrived before it.
                let placeholder = serde_json::from_str::<serde_json::Map<String, Value>>(given)
                    .is_ok_and(|fields| fields.is_empty());
                let mut opened_whole = None;
                if opening && !given.trim().is_empty() && !placeholder {
                    if call.arguments.is_empty() {
                        given.clone_into(&mut call.arguments);
                        args.add(seq, given);
                    }
                    // Whole, they have to be those of the call. They are not
                    // its last word, as the pieces may be sent after them.
                    let mut whole = args.clone();
                    whole.finish(seq, given);
                    opened_whole = Some(whole);
                } else if !args.finished.is_empty() {
                    call.arguments = args.latest();
                }
                let arguments = call.arguments.clone();
                self.unshown.remove(&index);
                if let Some(whole) = opened_whole
                    && let Some(said) = self.args.insert(index, whole)
                {
                    if let Some(message) = self.contradiction() {
                        return vec![StreamChunk::Error { message }];
                    }
                    self.args.insert(index, said);
                }
                (name.map(str::to_owned), arguments)
            }
        };
        let has_fragment = kind == "response.function_call_arguments.delta"
            && (payload["delta"].is_string() || !fragment.is_empty());
        if (name.is_some() || has_fragment)
            && let Ok(index) = u32::try_from(index)
        {
            chunks.push(StreamChunk::ToolPreparing {
                index,
                name,
                arguments: fragment,
            });
        }
        self.emit_ready(Some(index), &mut chunks);
        chunks
    }

    fn check_emitted_continuation(
        at: &str,
        emitted: &ToolCall,
        kind: &str,
        payload: &Value,
        item: &Value,
    ) -> Vec<StreamChunk> {
        match kind {
            "response.function_call_arguments.delta" => match payload.get("delta") {
                Some(Value::String(delta)) if delta.trim().is_empty() => Vec::new(),
                Some(Value::String(_)) => vec![StreamChunk::Error {
                    message: format!(
                        "Responses stream sent extra tool arguments after call '{}' {at} completed",
                        emitted.name
                    ),
                }],
                _ => vec![StreamChunk::Error {
                    message: format!(
                        "Responses stream sent malformed tool argument delta after call '{}' {at} completed",
                        emitted.name
                    ),
                }],
            },
            "response.function_call_arguments.done" => {
                if let Some(raw_id) = item.get("call_id")
                    && !raw_id.is_null()
                {
                    match raw_id.as_str() {
                        Some(id) if !id.is_empty() && id != emitted.call_id => {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream confirmed conflicting call_id '{id}' for call {at}"
                                ),
                            }];
                        }
                        Some(_) => {}
                        None => {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream sent non-string call_id confirmation for '{}' {at}",
                                    emitted.name
                                ),
                            }];
                        }
                    }
                }
                if let Some(raw_name) = item.get("name")
                    && !raw_name.is_null()
                {
                    match raw_name.as_str() {
                        Some(name) if !name.is_empty() && name != emitted.name => {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream confirmed conflicting tool name '{name}' for call {at}"
                                ),
                            }];
                        }
                        Some(_) => {}
                        None => {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream sent non-string tool name confirmation for '{}' {at}",
                                    emitted.name
                                ),
                            }];
                        }
                    }
                }
                let Some(raw) = item.get("arguments").and_then(Value::as_str) else {
                    return vec![StreamChunk::Error {
                        message: format!(
                            "Responses stream sent non-string arguments confirmation for '{}' {at}",
                            emitted.name
                        ),
                    }];
                };
                if raw.trim().is_empty() {
                    return Vec::new();
                }
                match serde_json::from_str::<Value>(raw) {
                    Ok(parsed) if parsed == emitted.arguments => Vec::new(),
                    Ok(_) => vec![StreamChunk::Error {
                        message: format!(
                            "Responses stream confirmed conflicting arguments for '{}' {at}",
                            emitted.name
                        ),
                    }],
                    Err(error) => vec![StreamChunk::Error {
                        message: format!(
                            "Responses stream sent malformed arguments confirmation for '{}' {at}: {error}",
                            emitted.name
                        ),
                    }],
                }
            }
            _ => {
                if let Some(raw_id) = item.get("call_id")
                    && !raw_id.is_null()
                {
                    match raw_id.as_str() {
                        Some(id) if !id.is_empty() && id != emitted.call_id => {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream confirmed conflicting call_id '{id}' for call {at}"
                                ),
                            }];
                        }
                        Some(_) => {}
                        None => {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream sent non-string call_id confirmation for '{}' {at}",
                                    emitted.name
                                ),
                            }];
                        }
                    }
                }
                if let Some(raw_name) = item.get("name")
                    && !raw_name.is_null()
                {
                    match raw_name.as_str() {
                        Some(name) if !name.is_empty() && name != emitted.name => {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream confirmed conflicting tool name '{name}' for call {at}"
                                ),
                            }];
                        }
                        Some(_) => {}
                        None => {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream sent non-string tool name confirmation for '{}' {at}",
                                    emitted.name
                                ),
                            }];
                        }
                    }
                }
                if let Some(raw_args) = item.get("arguments")
                    && !raw_args.is_null()
                {
                    let Some(raw) = raw_args.as_str() else {
                        return vec![StreamChunk::Error {
                            message: format!(
                                "Responses stream sent non-string arguments confirmation for '{}' {at}",
                                emitted.name
                            ),
                        }];
                    };
                    if !raw.trim().is_empty()
                        && !serde_json::from_str::<serde_json::Map<String, Value>>(raw)
                            .is_ok_and(|fields| fields.is_empty())
                    {
                        match serde_json::from_str::<Value>(raw) {
                            Ok(parsed) if parsed == emitted.arguments => {}
                            Ok(_) => {
                                return vec![StreamChunk::Error {
                                    message: format!(
                                        "Responses stream confirmed conflicting arguments for '{}' {at}",
                                        emitted.name
                                    ),
                                }];
                            }
                            Err(error) => {
                                return vec![StreamChunk::Error {
                                    message: format!(
                                        "Responses stream sent malformed arguments confirmation for '{}' {at}: {error}",
                                        emitted.name
                                    ),
                                }];
                            }
                        }
                    }
                }
                Vec::new()
            }
        }
    }

    fn summary(&mut self, item: u64, part: u64, text: &str, delta: bool) -> Option<StreamChunk> {
        if text.is_empty() {
            return None;
        }
        let first = self.summaries.is_empty();
        let new_part = self.summaries.insert((item, part));
        if !new_part && !delta {
            return None;
        }
        let content = if new_part && !first {
            format!("\n\n{text}")
        } else {
            text.to_owned()
        };
        Some(StreamChunk::Reasoning {
            content,
            details: None,
        })
    }

    fn summary_event(&mut self, kind: &str, payload: &Value) -> Option<StreamChunk> {
        // Its item may be shown already, by its place. The finished item has
        // the words again.
        if let Ok(Some(id)) = OutputPositions::item_id(payload)
            && payload["output_index"].is_null()
            && !self.positions.by_id.contains_key(id)
            && self.positions.any_unnamed()
        {
            return None;
        }
        let item = match self.place(payload, false, false) {
            Ok(placed) => placed?,
            Err(message) => {
                return (!self.calls_closed()).then_some(StreamChunk::Error { message });
            }
        };
        if let Some(index) = payload["summary_index"].as_u64() {
            self.current_part.insert(item, index);
        }
        let part = self.current_part.get(&item).copied().unwrap_or(0);
        let text = match kind {
            "response.reasoning_summary_text.delta" => payload["delta"].as_str()?,
            "response.reasoning_summary_text.done" => payload["text"].as_str()?,
            "response.reasoning_summary_part.done" if payload["part"]["type"] == "summary_text" => {
                payload["part"]["text"].as_str()?
            }
            _ => return None,
        };
        self.summary(
            item,
            part,
            text,
            kind == "response.reasoning_summary_text.delta",
        )
    }

    fn finished_summary(&mut self, index: u64, item: &Value) -> Vec<StreamChunk> {
        summary_parts(item)
            .filter_map(|(part, text)| self.summary(index, part, text, false))
            .collect()
    }
}

/// LLM provider for the OpenAI Responses API.
#[derive(Clone)]
pub struct ResponsesProvider {
    config: ProviderConfig,
}

impl ResponsesProvider {
    /// Create a provider from a resolved configuration.
    pub fn from_config(config: ProviderConfig) -> Self {
        Self { config }
    }

    /// Build default headers — includes Authorization if an API key is present.
    fn build_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Some(ref key) = self.config.api_key
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", key.expose_secret()))
        {
            headers.insert(reqwest::header::AUTHORIZATION, val);
        }
        headers
    }

    fn make_http_client(&self, stream: bool) -> Result<HttpClient, ProviderError> {
        HttpClient::new(
            self.config.provider_id_or(ADAPTER),
            self.config.base_url.clone(),
            self.build_headers(),
            stream,
            self.config.call_wrapper().cloned(),
        )
    }

    /// `messages` as the request to `model` sends them, carrying the
    /// reasoning items this provider's `model` produced, unless the model is
    /// set to have none sent back, and the reasoning a step supplied where
    /// the model accepts it.
    fn wire_input(&self, messages: &[ChatMessage], model: &str) -> Vec<ResponseItem> {
        let messages = self.config.messages_for_model(messages);
        let messages = crate::transcript::portable_call_ids(&messages);
        Self::convert_messages(&messages, &|kept| {
            self.config
                .sends_back(kept, NativeReasoningFormat::OpenaiResponses, ADAPTER, model)
        })
    }

    /// Convert `ChatMessage` list to Responses input items, each message
    /// opened by the kept reasoning items `sends_back` accepts.
    fn convert_messages(
        messages: &[ChatMessage],
        sends_back: &dyn Fn(&NativeReasoning) -> bool,
    ) -> Vec<ResponseItem> {
        messages
            .iter()
            .flat_map(|message| Self::convert_message(message, sends_back))
            .collect()
    }

    /// A message's items, opened by the reasoning items that led to it where
    /// `sends_back` accepts them.
    fn convert_message(
        message: &ChatMessage,
        sends_back: &dyn Fn(&NativeReasoning) -> bool,
    ) -> Vec<ResponseItem> {
        let mut items: Vec<ResponseItem> = message
            .reasoning()
            .iter()
            .filter(|kept| sends_back(kept))
            .map(|kept| ResponseItem::Reasoning {
                summary: kept
                    .item
                    .get("summary")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new())),
                encrypted_content: kept.item.get("encrypted_content").cloned(),
                content: None,
            })
            .chain(
                message
                    .supplied_reasoning()
                    .map(|text| ResponseItem::Reasoning {
                        summary: Value::Array(Vec::new()),
                        encrypted_content: None,
                        content: Some(serde_json::json!([
                            { "type": "reasoning_text", "text": text }
                        ])),
                    }),
            )
            .collect();
        items.extend(Self::convert_message_body(message));
        items
    }

    fn convert_message_body(message: &ChatMessage) -> Vec<ResponseItem> {
        if let Some(replay) = message.tool_replay()
            && let Some(items) = Self::convert_tool_replay_message(message, replay)
        {
            return items;
        }

        // The native GPT harness addresses instruction-role content as
        // "developer" (native-gpt-5.6-luna.json in the parity evidence).
        let role = match message.role() {
            Role::System => "developer",
            Role::User => "user",
            Role::Assistant => "assistant",
            // Tool rounds arrive in the replay shape, which
            // `ProviderConfig::messages_for_model` gives every one: only a
            // round's replay answers a call.
            Role::Tool => return Vec::new(),
        };

        let content = message
            .content()
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } if !text.is_empty() => {
                    Some(if message.role() == Role::Assistant {
                        ResponseContentPart::OutputText { text: text.clone() }
                    } else {
                        ResponseContentPart::InputText { text: text.clone() }
                    })
                }
                ContentPart::ImageUrl { url } => Some(ResponseContentPart::InputImage {
                    image_url: url.clone(),
                }),
                ContentPart::Text { .. } => None,
            })
            .collect::<Vec<_>>();

        if content.is_empty() {
            return Vec::new();
        }
        vec![ResponseItem::Message { role, content }]
    }

    fn convert_tool_replay_message(
        message: &ChatMessage,
        replay: &[ToolReplayPart],
    ) -> Option<Vec<ResponseItem>> {
        match message.role() {
            Role::Assistant => {
                let text: String = replay
                    .iter()
                    .filter_map(|part| match part {
                        ToolReplayPart::Text { text } => Some(text.as_str()),
                        ToolReplayPart::ToolCall { .. } | ToolReplayPart::ToolResult { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");

                let mut items = Vec::new();
                if !text.is_empty() {
                    items.push(ResponseItem::Message {
                        role: "assistant",
                        content: vec![ResponseContentPart::OutputText { text }],
                    });
                }
                for part in replay {
                    if let ToolReplayPart::ToolCall {
                        call_id,
                        name,
                        arguments,
                    } = part
                    {
                        items.push(ResponseItem::FunctionCall {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            arguments: serde_json::to_string(arguments).ok()?,
                        });
                    }
                }
                Some(items)
            }
            Role::User => {
                let outputs: Vec<ResponseItem> = replay
                    .iter()
                    .filter_map(|part| match part {
                        ToolReplayPart::ToolResult {
                            call_id,
                            content,
                            images,
                            ..
                        } => Some(ResponseItem::FunctionCallOutput {
                            call_id: call_id.clone(),
                            output: FunctionOutput::of(content, images),
                        }),
                        ToolReplayPart::Text { .. } | ToolReplayPart::ToolCall { .. } => None,
                    })
                    .collect();

                if outputs.is_empty() {
                    None
                } else {
                    Some(outputs)
                }
            }
            Role::System | Role::Tool => None,
        }
    }

    fn convert_tool_definitions(definitions: &[Value]) -> Vec<ResponsesTool> {
        definitions
            .iter()
            .filter_map(|def| {
                let name = def.get("name")?.as_str()?.to_string();
                let description = def
                    .get("description")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                let parameters = def
                    .get("parameters")
                    .or_else(|| def.get("input_schema"))
                    .map(crate::tool_schema::provider_tool_schema)
                    .unwrap_or_else(|| serde_json::json!({"type": "object"}));

                Some(ResponsesTool {
                    tool_type: "function",
                    name,
                    description,
                    parameters,
                    strict: false,
                })
            })
            .collect()
    }

    /// What to ask the response to include: the encrypted content of its
    /// reasoning items, which is what a later request sends back. A model
    /// set to have its reasoning sent back is asked, and one set to have
    /// none is not; otherwise a model that reasons is — one OpenAI names as
    /// a reasoning model, or one the request sets a reasoning effort for —
    /// since a model that does not reason may refuse the ask.
    fn reasoning_include(&self, model: &str, sets_reasoning: bool) -> Vec<&'static str> {
        if self
            .config
            .asks_for_reasoning(sets_reasoning || is_openai_reasoning_model(model))
        {
            vec!["reasoning.encrypted_content"]
        } else {
            Vec::new()
        }
    }

    fn reasoning(&self, model: &str, effort: Option<String>) -> Option<ResponsesReasoning> {
        let reasons = match effort.as_deref() {
            Some(level) => level != "none",
            None => is_openai_reasoning_model(model) || self.config.asks_for_reasoning(false),
        };
        let summary = (reasons
            && !crate::retry::trying_correction()
            && !self.config.corrections.no_summary.contains(model))
        .then_some("auto");
        (effort.is_some() || summary.is_some()).then_some(ResponsesReasoning { effort, summary })
    }

    /// Low verbosity where the model's configuration answers that it is
    /// asked for short replies (`ModelEndpointConfig::asks_for_short_replies`).
    fn text_options(&self) -> Option<ResponsesTextOptions> {
        self.config
            .asks_for_short_replies
            .then_some(ResponsesTextOptions { verbosity: "low" })
    }

    /// The reasoning item a finished output item carries, kept for sending
    /// back to its `origin`; `None` for any other event or item.
    fn native_reasoning_chunk(event: &SseEvent, origin: &ReasoningOrigin) -> Option<StreamChunk> {
        if event.event_type.as_deref() != Some("response.output_item.done") {
            return None;
        }
        let payload = serde_json::from_str::<Value>(&event.data).ok()?;
        let item = payload.get("item")?;
        (item.get("type").and_then(Value::as_str) == Some("reasoning")).then(|| {
            StreamChunk::NativeReasoning(
                origin.keep(NativeReasoningFormat::OpenaiResponses, item.clone()),
            )
        })
    }

    /// Build the request body for a completion.
    ///
    /// `stop_sequences` has no Responses API mapping and is omitted.
    fn build_request(&self, request: &CompletionRequest, stream: bool) -> ResponsesRequest {
        let model = request
            .model
            .as_deref()
            .unwrap_or(&self.config.model)
            .to_string();
        let tools = Self::convert_tool_definitions(&request.tool_definitions);
        let effort = request
            .effort
            .as_ref()
            .and_then(|effort| openai_reasoning_effort(effort.control));

        ResponsesRequest {
            input: self.wire_input(&request.messages, &model),
            tool_choice: if tools.is_empty() {
                None
            } else {
                Some("auto".to_string())
            },
            tools,
            parallel_tool_calls: self.config.several_tool_calls,
            store: false,
            include: self.reasoning_include(&model, effort.is_some()),
            reasoning: self.reasoning(&model, effort),
            text: self.text_options(),
            model,
            max_output_tokens: request.max_tokens,
            temperature: request.temperature,
            stream: if stream { Some(true) } else { None },
            prompt_cache_key: crate::attribution::prompt_cache_key(),
        }
    }

    /// Build the request body for a tool-calling completion.
    fn build_tool_request(
        &self,
        request: &ToolCompletionRequest,
        stream: bool,
    ) -> ResponsesRequest {
        let model = request
            .model
            .as_deref()
            .unwrap_or(&self.config.model)
            .to_string();
        let tools = Self::convert_tool_definitions(&request.tool_definitions);

        ResponsesRequest {
            input: self.wire_input(&request.messages, &model),
            tool_choice: if tools.is_empty() {
                None
            } else {
                Some("auto".to_string())
            },
            tools,
            parallel_tool_calls: self.config.several_tool_calls,
            store: false,
            include: self.reasoning_include(&model, false),
            text: self.text_options(),
            reasoning: self.reasoning(&model, None),
            model,
            max_output_tokens: request.max_tokens,
            temperature: request.temperature,
            stream: if stream { Some(true) } else { None },
            prompt_cache_key: crate::attribution::prompt_cache_key(),
        }
    }

    /// Collect visible text and complete function calls from response output
    /// items. Unknown item kinds pass through harmlessly; a malformed
    /// function_call item is an error — silently dropping a call would turn
    /// a tool turn into an ordinary completion, and substituting arguments
    /// would execute a tool with a payload the model never emitted. A
    /// `refusal` content part is the model declining: its words are the
    /// reply's text and the response is a refusal, whatever its status.
    fn extract_output(items: &[Value]) -> Result<ResponseOutput, String> {
        let mut output = ResponseOutput::default();
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for part in parts {
                            match part.get("type").and_then(Value::as_str) {
                                Some("output_text") => {
                                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                                        output.text.push_str(text);
                                    }
                                }
                                Some("refusal") => {
                                    output.refused = true;
                                    if let Some(text) = part.get("refusal").and_then(Value::as_str)
                                    {
                                        output.text.push_str(text);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Some("function_call") if item["status"] != "incomplete" => {
                    output.calls.push(Self::parse_function_call_item(item)?);
                }
                _ => {}
            }
        }
        Ok(output)
    }

    /// Whether a response's output carries a refusal content part.
    fn item_refused(item: &Value) -> bool {
        item.get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts
                    .iter()
                    .any(|part| part.get("type").and_then(Value::as_str) == Some("refusal"))
            })
    }

    fn output_refused(response: &Value) -> bool {
        response
            .get("output")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(Self::item_refused))
    }

    fn parse_function_call_item(item: &Value) -> Result<ToolCall, String> {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .ok_or("function_call item without a tool name")?
            .to_string();
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("function_call item for '{name}' without a call_id"))?
            .to_string();
        let raw_arguments = item
            .get("arguments")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("function_call '{name}' ({call_id}) without arguments"))?;
        let arguments = serde_json::from_str(raw_arguments).map_err(|error| {
            format!("function_call '{name}' ({call_id}) carries malformed arguments: {error}")
        })?;
        Ok(ToolCall {
            call_id,
            name,
            arguments,
        })
    }

    fn finish_reason(
        status: Option<&str>,
        incomplete_reason: Option<&str>,
        has_tool_calls: bool,
        refused: bool,
    ) -> Result<FinishReason, ProviderError> {
        // A cutoff takes precedence over any calls completed before it.
        match status {
            Some("cancelled") => Err(ProviderError::InvalidResponse(
                "The provider cancelled the Responses request".into(),
            )),
            Some("queued" | "in_progress") => Err(ProviderError::InvalidResponse(
                "The provider returned a Responses reply before generation finished".into(),
            )),
            Some("incomplete") => match incomplete_reason {
                Some("max_output_tokens") => Ok(FinishReason::Length),
                Some("content_filter") => Ok(FinishReason::ContentFilter),
                _ if refused => Ok(FinishReason::Refusal),
                _ => Err(ProviderError::InvalidResponse(
                    "The provider returned an incomplete Responses reply without a recognised reason".into(),
                )),
            },
            _ if refused => Ok(FinishReason::Refusal),
            _ if has_tool_calls => Ok(FinishReason::ToolUse),
            Some("completed") => Ok(FinishReason::Stop),
            _ => Ok(FinishReason::Unknown),
        }
    }

    /// Parse one typed SSE event into stream chunks. Any event can tell which
    /// id a place has. That can contradict what was said of them before, or
    /// rule out the only way the arguments so far could be right, so both are
    /// judged after each event, whatever it was of.
    fn parse_stream_event_chunks(
        provider: &str,
        event: &SseEvent,
        seen: &mut SeenOutput,
    ) -> Vec<StreamChunk> {
        let mut chunks = Self::judged_event(provider, event, seen);
        if !chunks.iter().any(StreamChunk::fails_reply) {
            seen.tell_order(&mut chunks);
        }
        chunks
    }

    fn judged_event(provider: &str, event: &SseEvent, seen: &mut SeenOutput) -> Vec<StreamChunk> {
        seen.positions.learned = false;
        let mut chunks = Self::read_event(provider, event, seen);
        // The reply's end judges them itself, with the rest of its outcome.
        if chunks.iter().any(settles) || seen.calls_closed() {
            return chunks;
        }
        let payload = serde_json::from_str::<Value>(&event.data).unwrap_or_default();
        if let Err(message) = seen.identify(&payload) {
            return vec![StreamChunk::Error { message }];
        }
        if let Some(message) = seen.contradiction() {
            return vec![StreamChunk::Error { message }];
        }
        seen.positions.note_elsewhere(&payload);
        // An item whose id and place are both known can make another call whole,
        // and is no longer taken for one that it is not.
        if seen.positions.learned {
            let place = payload["output_index"].as_u64();
            let item = place.and_then(|place| seen.positions.by_position.get(&place).copied());
            seen.emit_ready(item, &mut chunks);
        }
        chunks
    }

    /// The first complete arguments release a named call. Servers that
    /// only send a completed item can still supply the whole call there.
    fn read_event(provider: &str, event: &SseEvent, seen: &mut SeenOutput) -> Vec<StreamChunk> {
        let Some(kind) = event.event_type.as_deref() else {
            return Vec::new();
        };
        match kind {
            // A refusal's words stream as their own deltas; they are the
            // reply's text, and the completed response marks the refusal.
            "response.output_text.delta" | "response.refusal.delta" => {
                if kind == "response.refusal.delta" {
                    seen.refused = true;
                }
                match serde_json::from_str::<Value>(&event.data) {
                    Ok(payload) => payload
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|delta| !delta.is_empty())
                        .map(|delta| {
                            vec![StreamChunk::Delta {
                                content: delta.to_string(),
                            }]
                        })
                        .unwrap_or_default(),
                    Err(error) => vec![Self::parse_error(error)],
                }
            }
            "response.refusal.done"
            | "response.content_part.added"
            | "response.content_part.done" => match serde_json::from_str::<Value>(&event.data) {
                Ok(payload) => {
                    seen.refused |=
                        kind == "response.refusal.done" || payload["part"]["type"] == "refusal";
                    Vec::new()
                }
                Err(error) => vec![Self::parse_error(error)],
            },
            "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done" => {
                match serde_json::from_str::<Value>(&event.data) {
                    Ok(payload) => seen.summary_event(kind, &payload).into_iter().collect(),
                    Err(error) => vec![Self::parse_error(error)],
                }
            }
            "response.output_item.added"
            | "response.function_call_arguments.delta"
            | "response.function_call_arguments.done" => {
                match serde_json::from_str::<Value>(&event.data) {
                    Ok(payload) => {
                        seen.observe_item(payload.get("item").unwrap_or(&payload));
                        seen.tool_progress(kind, &payload)
                    }
                    Err(error) => vec![Self::parse_error(error)],
                }
            }
            "response.output_item.done" => match serde_json::from_str::<Value>(&event.data) {
                Ok(payload) => {
                    let Some(item) = payload.get("item") else {
                        return Vec::new();
                    };
                    seen.observe_item(item);
                    let item_type = item
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let index = match seen.place(&payload, false, true) {
                        Ok(Some(index)) => index,
                        Ok(None) => return Vec::new(),
                        Err(message) => return vec![StreamChunk::Error { message }],
                    };
                    let at = seen.positions.label(index);
                    if item_type != "function_call" {
                        if seen.tools.get(index).is_some() {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream changed item type {at} from 'function_call' to '{item_type}'"
                                ),
                            }];
                        }
                        if let Some(prev) = seen.item_types.get(&index)
                            && prev != item_type
                        {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream changed item type {at} from '{prev}' to '{item_type}'"
                                ),
                            }];
                        }
                        seen.item_types.insert(index, item_type.to_owned());
                        let mut chunks = seen.finished_summary(index, item);
                        seen.emit_ready(None, &mut chunks);
                        return chunks;
                    }
                    if let Some(prev) = seen.item_types.get(&index)
                        && prev != "function_call"
                    {
                        return vec![StreamChunk::Error {
                            message: format!(
                                "Responses stream changed item type {at} from '{prev}' to 'function_call'"
                            ),
                        }];
                    }
                    seen.item_types.insert(index, "function_call".to_owned());
                    // The output limit leaves a call `incomplete`, its arguments cut
                    // off; the `response.incomplete` that follows says why.
                    if item["status"] == "incomplete" {
                        if seen.tools.emitted(index).is_some() {
                            return vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream marked already-completed call {at} as incomplete"
                                ),
                            }];
                        }
                        return Vec::new();
                    }
                    if let Some(emitted) = seen.tools.emitted(index).cloned() {
                        return match Self::parse_function_call_item(item) {
                            Ok(parsed) if parsed == emitted => {
                                let mut chunks = Vec::new();
                                seen.emit_ready(None, &mut chunks);
                                chunks
                            }
                            Ok(_) => vec![StreamChunk::Error {
                                message: format!(
                                    "Responses stream confirmed conflicting function_call {at}"
                                ),
                            }],
                            Err(message) => vec![StreamChunk::Error { message }],
                        };
                    }
                    if seen.calls_closed() {
                        return Vec::new();
                    }
                    match Self::parse_function_call_item(item) {
                        Ok(call) => {
                            if let Some(pending) = seen.tools.pending(index) {
                                if !pending.call_id.is_empty() && pending.call_id != call.call_id {
                                    return vec![StreamChunk::Error {
                                        message: format!(
                                            "Responses stream changed call_id {at} from '{}' to '{}'",
                                            pending.call_id, call.call_id
                                        ),
                                    }];
                                }
                                if !pending.name.is_empty() && pending.name != call.name {
                                    return vec![StreamChunk::Error {
                                        message: format!(
                                            "Responses stream changed tool name {at} from '{}' to '{}'",
                                            pending.name, call.name
                                        ),
                                    }];
                                }
                            }
                            seen.finish_item(index, &call);
                            let mut chunks = Vec::new();
                            seen.emit_ready(Some(index), &mut chunks);
                            chunks
                        }
                        Err(message) => vec![StreamChunk::Error { message }],
                    }
                }
                Err(error) => vec![Self::parse_error(error)],
            },
            "response.completed" | "response.incomplete" | "response.failed" => {
                let response = match serde_json::from_str::<Value>(&event.data) {
                    Ok(payload) => match payload.get("response") {
                        Some(response) => response.clone(),
                        None => return vec![Self::parse_error("event carries no response")],
                    },
                    Err(error) => return vec![Self::parse_error(error)],
                };
                let failed = kind == "response.failed"
                    || response["status"] == "failed"
                    || !response["error"].is_null();
                seen.refused |= Self::output_refused(&response);
                let status = terminal_status(
                    response["status"].as_str(),
                    response["output"].as_array().map_or(&[], Vec::as_slice),
                    seen.incomplete
                        || kind == "response.incomplete"
                        || !response["incomplete_details"].is_null(),
                );
                let mut finish = Self::finish_reason(
                    status,
                    response
                        .pointer("/incomplete_details/reason")
                        .and_then(Value::as_str),
                    seen.tool_call,
                    seen.refused,
                );
                let allow_calls = !failed
                    && finish
                        .as_ref()
                        .is_ok_and(|reason| !reason.cuts_off_tool_calls());
                // A failed response still reports what it spent; the counts
                // go ahead of the outcome so the account keeps them.
                let mut chunks = Vec::new();
                let mut output_error = seen.unreadable.take().filter(|_| allow_calls);
                seen.ended = true;
                let mut final_calls: Vec<(u64, ToolCall)> = Vec::new();
                let mut claimed_tool_indices = std::collections::BTreeSet::new();
                let mut non_tool_positions: Vec<(u64, String)> = Vec::new();
                if let Some(items) = response["output"].as_array() {
                    let calls =
                        seen.match_listed(items, kind, allow_calls)
                            .unwrap_or_else(|message| {
                                output_error.get_or_insert(message);
                                BTreeMap::new()
                            });
                    let mut kinds: BTreeMap<&str, &Value> = BTreeMap::new();
                    for item in items {
                        if let Some(id) = item["id"].as_str().filter(|id| !id.is_empty())
                            && *kinds.entry(id).or_insert(&item["type"]) != &item["type"]
                            && allow_calls
                        {
                            output_error.get_or_insert_with(|| {
                                format!("Responses {kind} listed item '{id}' as two types")
                            });
                        }
                    }
                    for (index, item) in items.iter().enumerate() {
                        let item_type = item
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        if item_type == "function_call" {
                            let Some(&resolved) = calls.get(&index) else {
                                continue;
                            };
                            claimed_tool_indices.insert(resolved);
                            let at = seen.positions.label(resolved);
                            if output_error.is_some() {
                                continue;
                            }
                            let emitted = seen.tools.emitted(resolved).cloned();
                            if let Some(emitted) = emitted {
                                if item["status"] == "incomplete" {
                                    output_error = Some(format!(
                                        "Responses {kind} marked already-completed call '{}' {at} as incomplete",
                                        emitted.name
                                    ));
                                } else {
                                    match Self::parse_function_call_item(item) {
                                        Ok(parsed) if parsed == emitted => {}
                                        Ok(_) => {
                                            output_error = Some(format!(
                                                "Responses {kind} confirmed conflicting function_call for '{}' {at}",
                                                emitted.name
                                            ));
                                        }
                                        Err(message) => output_error = Some(message),
                                    }
                                }
                            } else if allow_calls {
                                if let Some(prev) = seen.item_types.get(&resolved)
                                    && prev != "function_call"
                                {
                                    output_error = Some(format!(
                                        "Responses {kind} changed item type {at} from '{prev}' to 'function_call'"
                                    ));
                                    continue;
                                }
                                match Self::parse_function_call_item(item) {
                                    Ok(call) => {
                                        if let Some((stored_id, stored_name)) =
                                            seen.tools.slot_identity(resolved)
                                        {
                                            if !stored_id.is_empty() && stored_id != call.call_id {
                                                output_error = Some(format!(
                                                    "Responses {kind} changed call_id {at} from '{stored_id}' to '{}'",
                                                    call.call_id
                                                ));
                                                continue;
                                            }
                                            if !stored_name.is_empty() && stored_name != call.name {
                                                output_error = Some(format!(
                                                    "Responses {kind} changed tool name {at} from '{stored_name}' to '{}'",
                                                    call.name
                                                ));
                                                continue;
                                            }
                                        }
                                        seen.finish_item(resolved, &call);
                                        // Listed twice, and not the same.
                                        if let Some(fault) = seen.args[&resolved].fault {
                                            output_error = Some(seen.fault_at(resolved, fault));
                                            continue;
                                        }
                                        // One listed twice is still one call.
                                        if final_calls.iter().all(|(known, _)| *known != resolved) {
                                            final_calls.push((resolved, call));
                                        }
                                    }
                                    Err(message) => output_error = Some(message),
                                }
                            }
                        } else {
                            let known = item["id"]
                                .as_str()
                                .and_then(|id| seen.positions.by_id.get(id))
                                .copied();
                            let resolved = seen.positions.final_item(index as u64, item);
                            chunks.extend(seen.finished_summary(resolved, item));
                            if output_error.is_some() {
                                continue;
                            }
                            if item["id"].as_str().is_some_and(|id| !id.is_empty()) {
                                if let Some(resolved) = known {
                                    if seen.tools.get(resolved).is_some() {
                                        let at = seen.positions.label(resolved);
                                        output_error = Some(format!(
                                            "Responses {kind} changed item type {at} from 'function_call' to '{item_type}'"
                                        ));
                                    }
                                } else {
                                    non_tool_positions.push((index as u64, item_type.to_owned()));
                                }
                            } else {
                                non_tool_positions.push((index as u64, item_type.to_owned()));
                            }
                        }
                    }
                }
                if output_error.is_none() {
                    for (place, item_type) in non_tool_positions {
                        let Some(&idx) = seen.positions.by_position.get(&place) else {
                            continue;
                        };
                        if !claimed_tool_indices.contains(&idx) && seen.tools.get(idx).is_some() {
                            let at = seen.positions.label(idx);
                            output_error = Some(format!(
                                "Responses {kind} changed item type {at} from 'function_call' to '{item_type}'"
                            ));
                            break;
                        }
                    }
                }
                let mut unlisted = Vec::new();
                if allow_calls && output_error.is_none() {
                    match seen.settle_unlisted(&claimed_tool_indices) {
                        Ok(given) => unlisted = given,
                        Err(message) => output_error = Some(message),
                    }
                    output_error = output_error.or_else(|| seen.contradiction());
                }
                if allow_calls && output_error.is_none() {
                    for (resolved, call) in final_calls {
                        finish = Ok(FinishReason::ToolUse);
                        chunks.push(seen.send(resolved, call));
                    }
                    let given = chunks.len();
                    chunks.extend(unlisted);
                    seen.emit_ready(None, &mut chunks);
                    if chunks.len() > given {
                        finish = Ok(FinishReason::ToolUse);
                    }
                }
                if let Some(usage) = response.get("usage").and_then(ResponsesUsage::from_event) {
                    chunks.push(StreamChunk::Usage(usage));
                }
                if failed {
                    seen.error = response.get("error").cloned();
                    chunks.push(crate::http::stream_failure(
                        provider,
                        &response["error"],
                        || {
                            response
                                .pointer("/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("response failed without a message")
                                .to_owned()
                        },
                    ));
                    return chunks;
                }
                if let Some(message) = output_error {
                    chunks.push(StreamChunk::Error { message });
                    return chunks;
                }
                chunks.push(match finish {
                    Ok(reason) => StreamChunk::Done {
                        finish_reason: Some(reason),
                    },
                    Err(error) => crate::http::failure_chunk(error),
                });
                chunks
            }
            "error" => {
                let payload = serde_json::from_str::<Value>(&event.data).unwrap_or_default();
                let error = payload.get("error").unwrap_or(&payload);
                seen.error = Some(error.clone());
                vec![crate::http::stream_failure(provider, error, || {
                    error["message"]
                        .as_str()
                        .unwrap_or("provider stream error")
                        .to_owned()
                })]
            }
            _ => Vec::new(),
        }
    }

    fn parse_error(error: impl std::fmt::Display) -> StreamChunk {
        StreamChunk::Error {
            message: format!("failed to parse Responses SSE payload: {error}"),
        }
    }
    fn request_document(body: &ResponsesRequest, stream: bool) -> serde_json::Value {
        serde_json::json!({
            "provider": "openai",
            "protocol": "responses",
            "stream": stream,
            "body": body,
            "divergences": RESPONSES_REQUEST_DIVERGENCES,
        })
    }

    async fn complete_request(
        &self,
        build: impl Fn() -> ResponsesRequest,
        report: &CallReport<'_>,
    ) -> Result<(ResponsesResponse, ResponseOutput), ProviderError> {
        // On the heap, so that no caller holds two attempts across its await.
        let attempt = || Box::pin(self.complete_attempt(&build, report));
        match attempt().await {
            Err((refusal, true)) => {
                resend_whole(
                    Correction::Stated,
                    refusal,
                    self.config.api_key.as_deref(),
                    report,
                    async { attempt().await.map_err(|(error, _)| error) },
                )
                .await
            }
            outcome => outcome.map_err(|(error, _)| error),
        }
    }

    /// One request and its reply. A failure says whether it was a refusal
    /// of the summary asked for.
    async fn complete_attempt(
        &self,
        build: &impl Fn() -> ResponsesRequest,
        report: &CallReport<'_>,
    ) -> Result<(ResponsesResponse, ResponseOutput), (ProviderError, bool)> {
        let trying = crate::retry::trying_correction();
        let body = build();
        let response = self.complete_once(&body, report).await.map_err(|error| {
            let summary_refused = body.summary_refused(&error);
            (error, summary_refused)
        })?;
        let failed = |message: &str| {
            ProviderError::InvalidResponse(crate::provider::without_key(
                message,
                self.config.api_key.as_deref(),
            ))
        };
        if let Some(error) = &response.error {
            let message = error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .unwrap_or("response failed without a message");
            let summary_refused =
                response.output.is_empty() && body.summary_diagnostic(error, false);
            let message = crate::context_length::with_reason(error, message.to_owned());
            return Err((failed(&message), summary_refused));
        }
        if response.status.as_deref() == Some("failed") {
            return Err((failed("response failed without a message"), false));
        }
        let output = Self::extract_output(&response.output)
            .map_err(|error| (ProviderError::InvalidResponse(error), false))?;
        if trying && (!output.text.trim().is_empty() || !output.calls.is_empty()) {
            self.config.corrections.no_summary.remember(&body.model);
        }
        Ok((response, output))
    }

    async fn complete_once(
        &self,
        body: &ResponsesRequest,
        report: &CallReport<'_>,
    ) -> Result<ResponsesResponse, ProviderError> {
        let client = self.make_http_client(false)?;
        let response: ResponsesResponse = client
            .post_json(
                ProviderCallPurpose::Round,
                RESPONSES_PATH,
                body,
                |rewritten: Option<bytes::Bytes>| {
                    report(CallObservation::RequestSent {
                        model: body.model.clone(),
                        request: crate::call_wrapper::as_sent(
                            Self::request_document(body, false),
                            rewritten.as_ref(),
                        ),
                    });
                },
            )
            .await?;
        if let Some(model) = &response.model {
            report(CallObservation::ResponseModel(model.clone()));
        }
        if let Some(usage) = &response.usage {
            report(CallObservation::Usage(usage.token_usage()));
        }
        let summary = summary_text(&response.output);
        if !summary.is_empty() {
            report(CallObservation::Reasoning(summary));
        }
        Ok(response)
    }
}

// ---------------------------------------------------------------------------
// LlmProvider implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl LlmProvider for ResponsesProvider {
    fn model_id(&self) -> &str {
        &self.config.model
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        model_effort_capability(model)
    }

    fn provider_request_snapshot(&self, request: &CompletionRequest, stream: bool) -> Value {
        Self::request_document(&self.build_request(request, stream), stream)
    }

    fn provider_request_destination(
        &self,
        _: &CompletionRequest,
        _: bool,
    ) -> Option<ProviderAttemptDestination> {
        request_destination(&self.config.base_url, RESPONSES_PATH)
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete_reporting(request, &|_| {}).await
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let (response, output) = self
            .complete_request(|| self.build_request(&request, false), report)
            .await?;

        Ok(CompletionResponse {
            usage: response.usage.as_ref().map(|usage| usage.token_usage()),
            finish_reason: response.finish_reason(&output)?,
            content: output.text,
            provider_stop_reason: None,
            cost: None,
            model: response.model,
            upstream: response.provider,
        })
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.complete_with_tools_reporting(request, &|_| {}).await
    }

    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        let (response, output) = self
            .complete_request(|| self.build_tool_request(&request, false), report)
            .await?;

        Ok(ToolCompletionResponse {
            usage: response.usage.as_ref().map(|usage| usage.token_usage()),
            finish_reason: response.finish_reason(&output)?,
            cost: None,
            content: output.text,
            tool_calls: if output.refused {
                Vec::new()
            } else {
                output.calls
            },
            model: response.model,
            upstream: response.provider,
        })
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let body = self.build_request(&request, true);
        let client = self.make_http_client(true);
        let origin = self.config.reasoning_origin(ADAPTER, &body.model);

        let provider = self.clone();
        let correction = crate::retry::correction_reporter();
        let trying = crate::retry::trying_correction();
        let document = Self::request_document(&body, true);

        spawn_stream_forwarder(move |tx| async move {
            let client = match client {
                Ok(client) => client,
                Err(error) => {
                    let _ = tx.send(crate::http::failure_chunk(error));
                    return;
                }
            };
            let departure = crate::call_wrapper::StreamDeparture::default();
            let (mut terminal, refused) = match client
                .post_stream(
                    ProviderCallPurpose::Round,
                    RESPONSES_PATH,
                    &body,
                    HeaderMap::new(),
                    departure.reporter(&tx, document),
                )
                .await
            {
                Ok((metadata, sse_stream)) => {
                    let Some(end) =
                        forward_responses_stream(metadata, origin, sse_stream, &tx).await
                    else {
                        return;
                    };
                    let refused = matches!(end.terminal, StreamChunk::Error { .. })
                        && end
                            .initial_error
                            .as_ref()
                            .is_some_and(|error| body.summary_diagnostic(error, false));
                    if trying && end.saw_output && matches!(end.terminal, StreamChunk::Done { .. })
                    {
                        provider.config.corrections.no_summary.remember(&body.model);
                    }
                    (end.terminal, refused)
                }
                Err(error) => {
                    let refused = body.summary_refused(&error);
                    (crate::http::failure_chunk(error), refused)
                }
            };
            crate::provider::mask_failure(&mut terminal, provider.config.api_key.as_deref());
            if refused {
                if let Some(correction) = correction {
                    correction(Correction::Stated);
                } else {
                    return resend_stream(Correction::Stated, &provider, request, tx, terminal)
                        .await;
                }
            }
            if matches!(terminal, StreamChunk::Done { .. }) {
                let _ = tx.send(terminal);
            } else {
                departure.fail(&tx, terminal);
            }
        })
    }
}

/// Whether a chunk is the outcome of the reply, after which none is read.
fn settles(chunk: &StreamChunk) -> bool {
    matches!(
        chunk,
        StreamChunk::Done { .. } | StreamChunk::Error { .. } | StreamChunk::ProviderFailure(_)
    )
}

struct StreamEnd {
    saw_output: bool,
    terminal: StreamChunk,
    initial_error: Option<Value>,
}

/// Forward a Responses event stream as chunks, closing it with the
/// provider's account of the reply ahead of its outcome. `origin` is the
/// provider and model the request went to, for which the stream's reasoning
/// is kept.
async fn forward_responses_stream(
    metadata: StreamResponseMetadata,
    origin: ReasoningOrigin,
    sse_stream: impl Stream<Item = Result<SseEvent, ProviderError>>,
    tx: &tokio::sync::mpsc::UnboundedSender<StreamChunk>,
) -> Option<StreamEnd> {
    tokio::pin!(sse_stream);
    let mut seen = SeenOutput::default();
    let mut output = ModelOutputWitness::default();
    let wrapped = metadata.wrapped.clone();
    let mut witness = ResponsesStreamWitness::new(metadata);
    // Give the consumer the current account before the frame's content, so
    // it can settle the round even when Stop drops this stream.
    let mut latest = witness.snapshot();
    if tx
        .send(StreamChunk::ProviderResponseWitness(latest.clone()))
        .is_err()
    {
        return None;
    }
    let mut queue_closed = false;
    let terminal = 'events: loop {
        let Some(result) = sse_stream.next().await else {
            break None;
        };
        let event = match result {
            Err(error @ ProviderError::CallStopped { .. }) => {
                let _ = tx.send(crate::http::failure_chunk(error));
                return None;
            }
            Err(error) => {
                let message = if witness.has_content() {
                    format!("the Responses reply was cut off: {error}")
                } else {
                    error.to_string()
                };
                break Some(StreamChunk::Error { message });
            }
            Ok(event) if event.data == crate::http::END_OF_EVENTS => break None,
            Ok(event) => event.with_payload_type(),
        };
        let chunks =
            ResponsesProvider::parse_stream_event_chunks(origin.provider_id(), &event, &mut seen);
        // Close before forwarding even the accounting for this event. A
        // failure before any calls must still be free to retry.
        if !queue_closed
            && (seen.refused
                || seen.incomplete
                || (seen.unreadable.is_some() && output.sent_tool_calls)
                || chunks.iter().any(|chunk| output.closes_queue(chunk)))
        {
            queue_closed = true;
            let _ = tx.send(StreamChunk::ToolCallsClosed);
        }
        if witness.observe(&event, tx) {
            let snapshot = witness.snapshot();
            if snapshot != latest {
                latest = snapshot;
                if tx
                    .send(StreamChunk::ProviderResponseWitness(latest.clone()))
                    .is_err()
                {
                    return None;
                }
            }
        }

        if let Some(chunk) = ResponsesProvider::native_reasoning_chunk(&event, &origin) {
            let _ = tx.send(chunk);
        }
        for chunk in chunks {
            let settles = settles(&chunk);
            let Some(chunk) = output.observe(chunk) else {
                break 'events Some(output.anomaly("Responses"));
            };
            if settles {
                break 'events Some(chunk);
            }
            if tx.send(chunk).is_err() {
                return None;
            }
        }
    };
    // A wrapper can still stop the call after the provider's last word.
    let terminal = terminal.unwrap_or_else(|| {
        stream_ended_early("Responses", witness.has_content() || output.saw_output)
    });
    if !queue_closed && output.closes_queue(&terminal) {
        let _ = tx.send(StreamChunk::ToolCallsClosed);
    }
    let terminal = crate::http::ReadOn::default()
        .settle(sse_stream.as_mut(), terminal, wrapped.as_ref())
        .await;
    Some(StreamEnd {
        saw_output: output.saw_output,
        terminal,
        initial_error: seen
            .error
            .filter(|_| !output.saw_output && !witness.has_content()),
    })
}

/// The provider's account of a Responses reply, without its content: the
/// status and transport details, the usage the response reports, and for
/// each kind of output item how many arrived and how many bytes of content
/// they carried. An item counts from the moment it opens and its bytes grow
/// with each delta, so a reply cut short still shows what it had sent; a
/// finished item's bytes are the whole item's content, so a reasoning item
/// counts its summary, its readable content and its encrypted content, and
/// a reply's reasoning shows here whether or not any of it was readable.
struct ResponsesStreamWitness {
    witness: ProviderResponseWitness,
    /// Each output item seen, by its place in the response's output.
    items: BTreeMap<u64, ItemTally>,
    positions: OutputPositions,
}

struct ItemTally {
    item_type: String,
    bytes: u64,
}

impl ResponsesStreamWitness {
    fn new(metadata: StreamResponseMetadata) -> Self {
        Self {
            witness: ProviderResponseWitness {
                http_status: metadata.status,
                request_id: metadata.request_id,
                ..ProviderResponseWitness::default()
            },
            items: BTreeMap::new(),
            positions: OutputPositions::default(),
        }
    }

    /// The item to count an event under. Nothing hangs on the count but the
    /// account, so the one item an id can be of is taken to have it.
    fn item_of(&mut self, payload: &Value, opening: bool, done: bool) -> Option<u64> {
        if let Ok(Some(id)) = OutputPositions::item_id(payload)
            && payload["output_index"].is_null()
            && !opening
            && !self.positions.by_id.contains_key(id)
            && self.positions.any_unnamed()
        {
            if !done {
                return None;
            }
            let items = self.positions.items.iter();
            let open: Vec<u64> = items
                .filter(|(_, item)| item.id.is_none() && item.open)
                .map(|(&key, _)| key)
                .collect();
            if let [only] = open.as_slice() {
                self.positions.learn(*only, None, Some(id));
            }
        }
        self.positions.resolve(payload, opening, done, None).ok()?
    }

    fn listed_item(&mut self, index: u64, item: &Value) -> u64 {
        let key = self.positions.final_item(index, item);
        if let Some(&there) = self.positions.by_position.get(&index)
            && self.positions.may_be_one(key, there)
        {
            self.positions.unite(there, key);
        }
        key
    }

    fn item(&mut self, index: u64, item_type: &str) -> &mut ItemTally {
        self.items.entry(index).or_insert_with(|| ItemTally {
            item_type: item_type.to_owned(),
            bytes: 0,
        })
    }

    fn observe(
        &mut self,
        event: &SseEvent,
        tx: &tokio::sync::mpsc::UnboundedSender<StreamChunk>,
    ) -> bool {
        let Some(kind) = event.event_type.as_deref() else {
            return false;
        };
        self.witness.terminal_event = Some(kind.to_owned());
        let Ok(payload) = serde_json::from_str::<Value>(&event.data) else {
            return true;
        };
        if let Some(model) = payload
            .pointer("/response/model")
            .and_then(Value::as_str)
            .filter(|model| !model.trim().is_empty())
        {
            self.witness.model = Some(model.to_owned());
        }
        for name in [
            payload.get("provider"),
            payload.pointer("/response/provider"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        {
            let _ = tx.send(StreamChunk::Upstream(name.to_owned()));
        }
        let item_type = |item: &Value| {
            item.get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned()
        };
        match kind {
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = payload.get("item")
                    && let Some(index) = self.item_of(
                        &payload,
                        kind == "response.output_item.added",
                        kind == "response.output_item.done",
                    )
                {
                    let item_type = item_type(item);
                    let tally = self.item(index, &item_type);
                    tally.item_type = item_type;
                    tally.bytes = tally.bytes.max(content_bytes(item));
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(args) = payload["arguments"].as_str()
                    && let Some(index) = self.item_of(&payload, false, false)
                {
                    let tally = self.item(index, "function_call");
                    tally.bytes = tally.bytes.max(args.len() as u64);
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                let Some(response) = payload.get("response") else {
                    return true;
                };
                if let Some(items) = response.get("output").and_then(Value::as_array) {
                    for (index, item) in items.iter().enumerate() {
                        let item_type = item_type(item);
                        let index = self.listed_item(index as u64, item);
                        let tally = self.item(index, &item_type);
                        tally.item_type = item_type;
                        tally.bytes = tally.bytes.max(content_bytes(item));
                    }
                }
                self.witness.stop_reason = response
                    .pointer("/incomplete_details/reason")
                    .or_else(|| response.get("status"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(usage) = response.get("usage").filter(|usage| usage.is_object()) {
                    self.witness.usage = ResponsesUsage::from_event(usage);
                }
            }
            delta if delta.rsplit('.').next() == Some("delta") => {
                if let Some(text) = payload.get("delta").and_then(Value::as_str)
                    && let Some(index) = self.item_of(&payload, false, false)
                {
                    self.item(index, delta_item_type(delta)).bytes += text.len() as u64;
                }
            }
            _ => {}
        }
        for (from, into) in std::mem::take(&mut self.positions.merged) {
            if let Some(other) = self.items.remove(&from) {
                self.item(into, &other.item_type).bytes += other.bytes;
            }
        }
        true
    }

    fn has_content(&self) -> bool {
        self.items
            .values()
            .any(|item| item.item_type != "unknown" && item.bytes > 0)
    }

    fn snapshot(&self) -> ProviderResponseWitness {
        let mut totals: BTreeMap<&str, (u32, u64)> = BTreeMap::new();
        for tally in self.items.values() {
            let total = totals.entry(&tally.item_type).or_default();
            total.0 += 1;
            total.1 += tally.bytes;
        }
        let mut witness = self.witness.clone();
        witness.content_blocks = totals
            .into_iter()
            .map(|(block_type, (count, bytes))| ProviderContentBlockWitness {
                block_type: block_type.to_owned(),
                count,
                bytes,
            })
            .collect();
        witness
    }
}

/// The kind of output item a delta event streams into, for a delta whose
/// item the stream did not open first.
fn delta_item_type(event_type: &str) -> &'static str {
    match event_type {
        "response.output_text.delta" | "response.refusal.delta" => "message",
        "response.function_call_arguments.delta" => "function_call",
        kind if kind.starts_with("response.reasoning") => "reasoning",
        _ => "unknown",
    }
}

/// The bytes of content an output item carries: every string in it other
/// than the fields that name or place the item.
fn content_bytes(value: &Value) -> u64 {
    const IDENTITY: [&str; 6] = ["id", "type", "status", "call_id", "name", "role"];
    match value {
        Value::String(text) => text.len() as u64,
        Value::Array(values) => values.iter().map(content_bytes).sum(),
        Value::Object(fields) => fields
            .iter()
            .filter(|(key, _)| !IDENTITY.contains(&key.as_str()))
            .map(|(_, value)| content_bytes(value))
            .sum(),
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{empty_completion_request, local_provider_config};
    use swage_core::ReasoningReplay;
    use swage_core::{ChatMessage, Role, ToolCall};

    // --- Message conversion ---

    #[test]
    fn convert_system_message_lands_as_developer_input_text() {
        let messages = vec![ChatMessage::new(Role::System, "You are helpful")];
        let items = ResponsesProvider::convert_messages(&messages, &|_| true);
        let json = serde_json::to_value(&items).unwrap();
        assert_eq!(json[0]["type"], "message");
        assert_eq!(json[0]["role"], "developer");
        assert_eq!(json[0]["content"][0]["type"], "input_text");
        assert_eq!(json[0]["content"][0]["text"], "You are helpful");
    }

    #[test]
    fn convert_user_image_lands_as_input_image() {
        let message = ChatMessage::new_parts(
            Role::User,
            vec![
                ContentPart::Text {
                    text: "Describe this image".into(),
                },
                ContentPart::ImageUrl {
                    url: "data:image/png;base64,cG5nLWJ5dGVz".into(),
                },
            ],
        );

        let json = serde_json::to_value(ResponsesProvider::convert_messages(&[message], &|_| true))
            .unwrap();
        assert_eq!(
            json[0]["content"],
            serde_json::json!([
                {"type": "input_text", "text": "Describe this image"},
                {"type": "input_image", "image_url": "data:image/png;base64,cG5nLWJ5dGVz"}
            ])
        );
    }

    #[test]
    fn convert_image_only_user_keeps_the_request_message() {
        let message = ChatMessage::new_parts(
            Role::User,
            vec![ContentPart::ImageUrl {
                url: "https://example.test/cat.png".into(),
            }],
        );

        let json = serde_json::to_value(ResponsesProvider::convert_messages(&[message], &|_| true))
            .unwrap();
        assert_eq!(
            json,
            serde_json::json!([{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_image", "image_url": "https://example.test/cat.png"}]
            }])
        );
    }

    #[test]
    fn convert_assistant_message_uses_output_text() {
        let messages = vec![ChatMessage::new(Role::Assistant, "Hi there")];
        let json = serde_json::to_value(ResponsesProvider::convert_messages(&messages, &|_| true))
            .unwrap();
        assert_eq!(json[0]["role"], "assistant");
        assert_eq!(json[0]["content"][0]["type"], "output_text");
    }

    #[test]
    fn convert_tool_result_becomes_function_call_output() {
        let msg = ChatMessage::tool_result("call_abc", "result text");
        let json = serde_json::to_value(ResponsesProvider::convert_messages(
            &crate::transcript::tool_rounds_replayed(&[msg]),
            &|_| true,
        ))
        .unwrap();
        assert_eq!(json[0]["type"], "function_call_output");
        assert_eq!(json[0]["call_id"], "call_abc");
        assert_eq!(json[0]["output"], "result text");
    }

    #[test]
    fn convert_assistant_tool_calls_become_function_call_items() {
        let msg = ChatMessage::assistant_tool_calls(
            "",
            vec![ToolCall {
                call_id: "call_1".into(),
                name: "search".into(),
                arguments: serde_json::json!({"query": "rust"}),
            }],
        );
        let json = serde_json::to_value(ResponsesProvider::convert_messages(
            &crate::transcript::tool_rounds_replayed(&[msg]),
            &|_| true,
        ))
        .unwrap();
        assert_eq!(json[0]["type"], "function_call");
        assert_eq!(json[0]["call_id"], "call_1");
        assert_eq!(json[0]["name"], "search");
        assert!(json[0]["arguments"].as_str().unwrap().contains("rust"));
    }

    #[test]
    fn convert_tool_round_replay_to_items() {
        let messages = swage_core::build_tool_round_messages(
            &[ToolCall {
                call_id: "call_1".into(),
                name: "shell".into(),
                arguments: serde_json::json!({ "command": "pwd" }),
            }],
            &[swage_core::ToolResult {
                call_id: "call_1".into(),
                content: "/workspace".into(),
                is_error: false,
            }],
            "",
        );
        let json = serde_json::to_value(ResponsesProvider::convert_messages(&messages, &|_| true))
            .unwrap();
        assert_eq!(json[0]["type"], "function_call");
        assert_eq!(json[0]["name"], "shell");
        assert_eq!(json[0]["arguments"], "{\"command\":\"pwd\"}");
        assert_eq!(json[1]["type"], "function_call_output");
        assert_eq!(json[1]["call_id"], "call_1");
        assert_eq!(json[1]["output"], "/workspace");
    }

    // --- Request building ---

    #[test]
    fn build_request_pins_the_native_envelope_constants() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let body = serde_json::to_value(provider.build_request(&empty_completion_request(), false))
            .unwrap();
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["store"], false);
        assert!(body.get("text").is_none());
        assert!(body.get("stop").is_none());
    }

    /// A request made for a session is sent the session as its cache key,
    /// so that its turns, their tool rounds and anything forked from it
    /// share one; a request outside a session is sent none.
    #[tokio::test]
    async fn a_sessions_requests_share_its_prompt_cache_key() {
        use crate::attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution};
        let provider = ResponsesProvider::from_config(local_provider_config());
        let outside =
            serde_json::to_value(provider.build_request(&empty_completion_request(), true))
                .unwrap();
        assert!(outside.get("prompt_cache_key").is_none());

        let session_id = uuid::Uuid::new_v4();
        let attribution = CompletionAttribution {
            session_id,
            turn_id: Some(uuid::Uuid::new_v4()),
        };
        let inside = COMPLETION_ATTRIBUTION
            .scope(attribution, async {
                serde_json::to_value(provider.build_request(&empty_completion_request(), true))
                    .unwrap()
            })
            .await;
        assert_eq!(inside["prompt_cache_key"], session_id.to_string());
    }

    /// The part of the input the cache served is kept with the usage, from a
    /// streamed event and a whole response alike.
    #[test]
    fn usage_says_how_much_of_the_input_the_cache_served() {
        let usage = ResponsesUsage::from_event(&serde_json::json!({
            "input_tokens": 2006,
            "input_tokens_details": { "cached_tokens": 1920 },
            "output_tokens": 300,
        }))
        .unwrap();
        assert_eq!(
            usage,
            swage_core::TokenUsage::new(2006, 300).with_cache(Some(1920), None, None)
        );
        let written = ResponsesUsage::from_event(&serde_json::json!({
            "input_tokens": 3000,
            "input_tokens_details": {
                "cached_tokens": 1200,
                "cache_write_tokens": 1800,
                "cache_write_tokens_details": { "ttl_30m_tokens": 0, "ttl_12h_tokens": 1800 },
            },
            "output_tokens": 30,
        }))
        .unwrap();
        assert_eq!(
            written,
            swage_core::TokenUsage::new(3000, 30)
                .with_cache(Some(1200), Some(1800), Some(1800))
                .with_write_lifetime(Some(12 * 60 * 60))
        );
        let unsaid = ResponsesUsage::from_event(&serde_json::json!({
            "input_tokens": 12,
            "output_tokens": 3,
        }))
        .unwrap();
        assert_eq!(unsaid, swage_core::TokenUsage::new(12, 3));
    }

    #[test]
    fn low_verbosity_is_sent_where_the_model_is_asked_for_short_replies() {
        for (asked, verbosity) in [(true, serde_json::json!("low")), (false, Value::Null)] {
            let provider =
                ResponsesProvider::from_config(local_provider_config().with_short_replies(asked));
            let body =
                serde_json::to_value(provider.build_request(&empty_completion_request(), true))
                    .unwrap();
            assert_eq!(body["text"]["verbosity"], verbosity);
            assert_eq!(body.get("text").is_some(), asked);
        }
    }

    #[tokio::test]
    async fn summaries_reach_the_stream_and_the_record_even_with_replay_off() {
        let server = crate::test_support::serve_requests(2, |body| {
            assert_eq!(body["reasoning"], serde_json::json!({"summary":"auto"}));
            assert!(body.get("include").is_none());
            if body["stream"] == true {
                return ("200 OK", "text/event-stream", concat!(
                    "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"Thinking\"}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"Hello\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
                ).into());
            }
            (
                "200 OK",
                "application/json",
                serde_json::json!({"output":[
                    {"type":"reasoning","encrypted_content":"opaque","summary":[
                        {"type":"summary_text","text":"Thinking"},
                        {"type":"other","text":"private"},
                        {"type":"summary_text","text":""},
                        {"type":"summary_text","text":"Planning"}
                    ]},
                    {"type":"reasoning","summary":[{"type":"summary_text","text":"Checking"}]},
                    {"type":"message","content":[{"type":"output_text","text":"Hello"}]}
                ]})
                .to_string(),
            )
        });
        let provider = ResponsesProvider::from_config(
            ProviderConfig::keyless("openai/gpt-5", server.base_url())
                .with_reasoning_replay(Some(ReasoningReplay::Off)),
        );
        let chunks: Vec<_> = provider.stream(empty_completion_request()).collect().await;
        assert!(
            chunks.iter().any(
                |c| matches!(c, StreamChunk::Reasoning { content, .. } if content == "Thinking")
            )
        );
        assert!(matches!(chunks.last(), Some(StreamChunk::Done { .. })));
        let observed = std::sync::Mutex::new(String::new());
        let reply = provider
            .complete_reporting(empty_completion_request(), &|event| {
                if let CallObservation::Reasoning(text) = event {
                    observed.lock().unwrap().push_str(&text);
                }
            })
            .await
            .unwrap();
        assert_eq!(reply.content, "Hello");
        assert_eq!(
            observed.into_inner().unwrap(),
            "Thinking\n\nPlanning\n\nChecking"
        );
    }

    fn hello(body: &Value) -> (&'static str, &'static str, String) {
        if body["stream"] == true {
            return ("200 OK", "text/event-stream", concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
                    ).into());
        }
        (
            "200 OK",
            "application/json",
            r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"Hello"}]}]}"#
                .into(),
        )
    }

    const SUMMARY_ERROR: &str =
        r#"{"param":"reasoning.summary","message":"Unsupported parameter"}"#;

    #[tokio::test]
    async fn a_transient_failure_retries_without_the_refused_summary() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for status in ["429 Too Many Requests", "503 Service Unavailable"] {
            for method in ["whole", "tools", "stream"] {
                let calls = AtomicUsize::new(0);
                let server = crate::test_support::serve_requests(3, move |body| {
                    let index = calls.fetch_add(1, Ordering::SeqCst);
                    if body["reasoning"]["summary"] == "auto" {
                        return ("400 Bad Request", "application/json", SUMMARY_ERROR.into());
                    }
                    if index == 1 {
                        return (status, "text/plain", "busy".into());
                    }
                    hello(&body)
                });
                let provider = crate::retry::RetryProvider::new(
                    ResponsesProvider::from_config(ProviderConfig::keyless(
                        "gpt-5",
                        server.base_url(),
                    )),
                    crate::retry::RetryConfig {
                        initial_backoff: std::time::Duration::ZERO,
                        ..Default::default()
                    },
                );
                let request = empty_completion_request();
                match method {
                    "stream" => {
                        let chunks: Vec<_> = provider.stream(request.clone()).collect().await;
                        assert!(
                            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
                            "{chunks:?}"
                        );
                        assert!(chunks.iter().any(|chunk| matches!(chunk, StreamChunk::Delta { content } if content == "Hello")));
                    }
                    "tools" => {
                        let reply = provider
                            .complete_with_tools(ToolCompletionRequest {
                                messages: vec![ChatMessage::new(Role::User, "Hello")],
                                model: None,
                                max_tokens: None,
                                temperature: None,
                                stop_sequences: None,
                                metadata: None,
                                tool_definitions: vec![
                                    serde_json::json!({"name":"search","description":"Search"}),
                                ],
                            })
                            .await
                            .unwrap();
                        assert_eq!(reply.content, "Hello");
                    }
                    _ => assert_eq!(
                        provider.complete(request.clone()).await.unwrap().content,
                        "Hello"
                    ),
                }
                assert!(
                    provider.provider_request_snapshot(&request, false)["body"]
                        .get("reasoning")
                        .is_none()
                );
            }
        }
    }

    /// The person never chose a summary, so once it is left out what they
    /// are told is what else the endpoint refused.
    #[tokio::test]
    async fn a_refusal_of_the_request_without_a_summary_is_the_one_told() {
        for retried in [false, true] {
            for stream in [false, true] {
                let server = crate::test_support::serve_requests(2, |body| {
                    let refusal = if body["reasoning"]["summary"] == "auto" {
                        SUMMARY_ERROR
                    } else {
                        r#"{"error":{"message":"This model is not available to you"}}"#
                    };
                    ("400 Bad Request", "application/json", refusal.into())
                });
                let bare = ResponsesProvider::from_config(ProviderConfig::keyless(
                    "gpt-5",
                    server.base_url(),
                ));
                let provider: Box<dyn LlmProvider> = if retried {
                    Box::new(crate::retry::RetryProvider::with_defaults(bare))
                } else {
                    Box::new(bare)
                };
                let request = empty_completion_request();
                let told = if stream {
                    let chunks: Vec<_> = provider.stream(request).collect().await;
                    format!("{:?}", chunks.last())
                } else {
                    provider.complete(request).await.unwrap_err().to_string()
                };
                assert!(told.contains("not available to you"), "{told}");
            }
        }
    }

    #[tokio::test]
    async fn a_late_summary_error_never_replays_output() {
        for first in [
            r#"{"type":"response.output_text.delta","delta":"Hello"}"#,
            r#"{"type":"response.reasoning_summary_text.done","text":"Thinking"}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{"}"#,
        ] {
            let server = crate::test_support::serve_sse_once(format!(
                "data: {first}\n\ndata: {{\"type\":\"error\",\"error\":{SUMMARY_ERROR}}}\n\n"
            ));
            let provider =
                ResponsesProvider::from_config(ProviderConfig::keyless("gpt-5", server.base_url()));
            let chunks: Vec<_> = provider.stream(empty_completion_request()).collect().await;
            assert!(
                matches!(chunks.last(), Some(StreamChunk::Error { message }) if message == "Unsupported parameter"),
                "{chunks:?}"
            );
            assert!(
                !chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::ProviderRequestSent { .. }))
            );
            assert!(!provider.config.corrections.no_summary.contains("gpt-5"));
        }
    }

    async fn embedded_summary_refusal(stream: bool, failed_event: bool) {
        let server = crate::test_support::serve_requests(2, move |body| {
            if body["reasoning"]["summary"] == "auto" {
                let failed = format!(r#"{{"status":"failed","error":{SUMMARY_ERROR}}}"#);
                if !stream {
                    return ("200 OK", "application/json", failed);
                }
                let frame = if failed_event {
                    format!(r#"{{"type":"response.failed","response":{failed}}}"#)
                } else {
                    format!(r#"{{"type":"error","error":{SUMMARY_ERROR}}}"#)
                };
                return (
                    "200 OK",
                    "text/event-stream",
                    format!("data: {{\"type\":\"response.created\"}}\n\ndata: {frame}\n\n"),
                );
            }
            assert!(body.get("reasoning").is_none());
            hello(&body)
        });
        let config = ProviderConfig::keyless("gpt-5", server.base_url());
        let provider = crate::retry::RetryProvider::new(
            ResponsesProvider::from_config(config.clone()),
            crate::retry::RetryConfig {
                max_retries: 0,
                ..Default::default()
            },
        );
        let request = empty_completion_request();
        if stream {
            let chunks: Vec<_> = provider.stream(request.clone()).collect().await;
            assert!(
                matches!(chunks.last(), Some(StreamChunk::Done { .. })),
                "{chunks:?}"
            );
            assert!(
                chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::Delta { content } if content == "Hello"))
            );
        } else {
            assert_eq!(
                provider.complete(request.clone()).await.unwrap().content,
                "Hello"
            );
        }
        let fresh = ResponsesProvider::from_config(config);
        assert!(fresh.build_request(&request, false).reasoning.is_none());
    }

    #[tokio::test]
    async fn summary_refusal_in_a_whole_reply() {
        embedded_summary_refusal(false, false).await;
    }

    #[tokio::test]
    async fn summary_refusal_in_an_initial_error() {
        embedded_summary_refusal(true, false).await;
    }

    #[tokio::test]
    async fn summary_refusal_in_a_failed_event() {
        embedded_summary_refusal(true, true).await;
    }

    async fn failed_summary_trial(stream: bool) {
        let server = crate::test_support::serve_requests(2, move |body| {
            if body["reasoning"]["summary"] == "auto" {
                return ("400 Bad Request", "application/json", SUMMARY_ERROR.into());
            }
            let call = r#"{"type":"function_call","name":"search","call_id":"c","arguments":"{"}"#;
            if stream {
                (
                    "200 OK",
                    "text/event-stream",
                    format!("data: {{\"type\":\"response.output_item.done\",\"item\":{call}}}\n\n"),
                )
            } else {
                (
                    "200 OK",
                    "application/json",
                    format!(r#"{{"output":[{call}]}}"#),
                )
            }
        });
        let provider =
            ResponsesProvider::from_config(ProviderConfig::keyless("gpt-5", server.base_url()));
        let request = empty_completion_request();
        if stream {
            let chunks: Vec<_> = provider.stream(request.clone()).collect().await;
            assert!(!matches!(chunks.last(), Some(StreamChunk::Done { .. })));
        } else {
            assert!(provider.complete(request.clone()).await.is_err());
        }
        assert_eq!(
            provider.provider_request_snapshot(&request, stream)["body"]["reasoning"]["summary"],
            "auto"
        );
    }

    #[tokio::test]
    async fn failed_summary_trial_whole() {
        failed_summary_trial(false).await;
    }

    #[tokio::test]
    async fn failed_summary_trial_stream() {
        failed_summary_trial(true).await;
    }

    #[test]
    fn input_summary_diagnostics_leave_the_request_alone() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let mut request = empty_completion_request();
        request.model = Some("gpt-5".into());
        let body = provider.build_request(&request, false);
        for message in [
            "Unsupported field input[0].reasoning.summary",
            "Invalid value for input.1.summary",
            "Unknown field 'summary' in input item 2",
            "Invalid reasoning summary in previous input",
            "[{'type':'extra_forbidden','loc': ('body', 'input', 0, 'summary')}]",
        ] {
            assert!(
                !body.summary_refused(&ProviderError::HttpError {
                    status: 400,
                    body: message.into()
                }),
                "{message}"
            );
        }
    }

    fn live_summary(chunks: &[StreamChunk]) -> String {
        chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::Reasoning { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn unindexed_deltas_and_finished_items_count_once() {
        let mut events = vec![];
        let mut items = vec![];
        for id in ["a", "b"] {
            let item = serde_json::json!({"id":id,"type":"reasoning","summary":[{"type":"summary_text","text":"Same"}]});
            for fragment in ["Sa", "me"] {
                events.push(Ok(event(
                    "response.reasoning_summary_text.delta",
                    &serde_json::json!({"item_id":id,"delta":fragment}).to_string(),
                )));
            }
            events.push(Ok(event(
                "response.output_item.done",
                &serde_json::json!({"item":item}).to_string(),
            )));
            items.push(item);
        }
        events.push(Ok(event(
            "response.completed",
            &serde_json::json!({"response":{"status":"completed","output":items}}).to_string(),
        )));
        let chunks = forwarded(events).await;
        let witness = witness_of(&chunks);
        assert_eq!(witness.content_blocks[0].count, 2);
        assert_eq!(witness.content_blocks[0].bytes, 8);
        let live = live_summary(&chunks);
        assert_eq!(live, "Same\n\nSame");
    }

    #[tokio::test]
    async fn unindexed_summary_items_survive_a_status_only_end() {
        for ids in [true, false] {
            let mut events = vec![];
            for text in ["First", "Second"] {
                let mut item = serde_json::json!({"type":"reasoning","summary":[{"type":"summary_text","text":text}]});
                if ids {
                    item["id"] = text.into();
                    events.push(Ok(event(
                        "response.reasoning_summary_text.done",
                        &serde_json::json!({"item_id":text,"summary_index":0,"text":text})
                            .to_string(),
                    )));
                }
                events.push(Ok(event(
                    "response.output_item.done",
                    &serde_json::json!({"item":item}).to_string(),
                )));
            }
            events.push(Ok(event(
                "response.completed",
                r#"{"response":{"status":"completed"}}"#,
            )));
            let chunks = forwarded(events).await;
            let live = live_summary(&chunks);
            let kept = chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::NativeReasoning(item) => Some(crate::recorded_reasoning(item)),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            assert_eq!(live, "First\n\nSecond");
            assert_eq!(kept, live);
        }
    }

    #[tokio::test]
    async fn a_refusal_drops_only_the_summary_on_streams_and_whole_replies() {
        for (stream, status) in [
            (true, "400 Bad Request"),
            (false, "400 Bad Request"),
            (true, "500 Internal Server Error"),
            (false, "500 Internal Server Error"),
        ] {
            let server = crate::test_support::serve_requests(2, move |body| {
                assert_eq!(body["reasoning"]["effort"], "low");
                assert_eq!(body["include"][0], "reasoning.encrypted_content");
                if body["reasoning"]["summary"] == "auto" {
                    return (
                        status,
                        "application/json",
                        r#"{"error":{"param":"reasoning","message":"Unrecognized key(s) in object: 'summary'"}}"#.into(),
                    );
                }
                assert!(body["reasoning"].get("summary").is_none());
                hello(&body)
            });
            let provider = ResponsesProvider::from_config(ProviderConfig::keyless(
                "gpt-5.5",
                server.base_url(),
            ));
            let request = CompletionRequest {
                effort: Some(swage_core::resolve_effort(
                    swage_core::Effort::Low,
                    &provider.effort_capability("gpt-5.5").unwrap(),
                )),
                ..empty_completion_request()
            };
            if stream {
                let chunks: Vec<_> = provider.stream(request.clone()).collect().await;
                assert!(
                    matches!(chunks.last(), Some(StreamChunk::Done { .. })),
                    "{chunks:?}"
                );
            } else {
                assert_eq!(
                    provider.complete(request.clone()).await.unwrap().content,
                    "Hello"
                );
            }
            assert_eq!(
                provider.provider_request_snapshot(&request, stream)["body"]["reasoning"],
                serde_json::json!({"effort":"low"})
            );
        }
    }

    #[tokio::test]
    async fn rejected_reasoning_object_is_removed_only_when_it_held_just_a_summary() {
        for stream in [false, true] {
            let server = crate::test_support::serve_requests(2, |body| {
                if let Some(reasoning) = body.get("reasoning") {
                    assert_eq!(*reasoning, serde_json::json!({"summary":"auto"}));
                    return (
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":{"param":"reasoning","message":"Unsupported parameter: 'reasoning' is not supported with this model."}}"#.into(),
                    );
                }
                hello(&body)
            });
            let provider =
                ResponsesProvider::from_config(ProviderConfig::keyless("gpt-5", server.base_url()));
            if stream {
                let retry = crate::retry::RetryProvider::with_defaults(provider.clone());
                let chunks: Vec<_> = retry.stream(empty_completion_request()).collect().await;
                assert!(matches!(chunks.last(), Some(StreamChunk::Done { .. })));
                assert!(chunks.iter().any(
                    |chunk| matches!(chunk,StreamChunk::Delta { content } if content=="Hello")
                ));
            } else {
                assert_eq!(
                    provider
                        .complete(empty_completion_request())
                        .await
                        .unwrap()
                        .content,
                    "Hello"
                );
            }
            assert!(
                provider
                    .build_request(&empty_completion_request(), stream)
                    .reasoning
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn a_tool_request_keeps_its_tools_when_the_summary_is_refused() {
        let server = crate::test_support::serve_requests(2, |body| {
            assert_eq!(body["tools"][0]["name"], "search");
            assert_eq!(body["tool_choice"], "auto");
            if body.get("reasoning").is_some() {
                return (
                    "422 Unprocessable Entity",
                    "application/json",
                    r#"{"detail":[{"loc":["body","reasoning","summary"],"type":"extra_forbidden"}]}"#.into(),
                );
            }
            hello(&body)
        });
        let provider =
            ResponsesProvider::from_config(ProviderConfig::keyless("gpt-5", server.base_url()));
        let reply = provider
            .complete_with_tools(ToolCompletionRequest {
                messages: vec![ChatMessage::new(Role::User, "Hello")],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![serde_json::json!({"name":"search","description":"Search"})],
            })
            .await
            .unwrap();
        assert_eq!(reply.content, "Hello");
    }

    #[test]
    fn validators_can_name_the_rejected_summary_in_the_message_or_path() {
        let provider =
            ResponsesProvider::from_config(ProviderConfig::keyless("gpt-5", "http://localhost"));
        let mut body = provider.build_request(&empty_completion_request(), true);
        let refused = |body: &ResponsesRequest, text: &str| {
            body.summary_refused(&ProviderError::HttpError {
                status: 400,
                body: text.into(),
            })
        };
        let parent = r#"{"error":{"message":"Unsupported parameter: 'reasoning' is not supported with this model.","param":"reasoning"}}"#;
        for effort in [None, Some("low".to_owned())] {
            body.reasoning.as_mut().unwrap().effort = effort;
            for diagnostic in [
                r#"{"error":{"param":"reasoning.summary","message":"Input should be 'concise' or 'detailed'"}}"#,
                r#"{"error":{"param":"reasoning.summary","message":"Invalid input: summaries are not supported by this model"}}"#,
                r#"{"error":{"param":"reasoning.summary","message":"Invalid input"}}"#,
                "Invalid input: unsupported parameter 'reasoning.summary'",
                "Invalid item: unsupported parameter 'reasoning.summary'",
            ] {
                assert!(refused(&body, diagnostic), "{diagnostic}");
            }
        }
        body.reasoning.as_mut().unwrap().effort = None;
        assert!(refused(&body, parent));
        assert!(refused(
            &body,
            r#"{"detail":[{"loc":["body","reasoning"],"type":"extra_forbidden"}]}"#
        ));
        assert!(!refused(
            &body,
            "Unsupported parameter reasoning.encrypted_content"
        ));
        body.reasoning.as_mut().unwrap().effort = Some("low".into());
        assert!(!refused(&body, parent));
        for message in [
            r#"{"error":{"message":"[{'type': 'extra_forbidden', 'loc': ('body', 'reasoning', 'summary'), 'msg': 'Extra inputs are not permitted', 'input': 'auto'}]","param":null}}"#,
            r#"{"error":{"message":"Unrecognized key(s) in object: 'summary'","param":"reasoning"}}"#,
            r#"{"error":{"message":"Unrecognized key(s) in object: 'summary'","param":null}}"#,
            r#"{"error":{"message":"Additional properties are not allowed ('summary' was unexpected)"}}"#,
            r#"{"error":{"message":"Invalid value for summary: auto"}}"#,
            r#"json: unknown field "summary""#,
            r#"{"error":{"param":"reasoning.summary","message":"Unsupported parameter"}}"#,
        ] {
            assert!(refused(&body, message), "{message}");
        }
        for unrelated in [
            r#"{"error":{"param":"input","message":"Invalid value for summary: auto"}}"#,
            r#"{"error":{"message":"Unknown field summary_length"}}"#,
            r#"{"detail":[{"loc":["body","input",0,"reasoning","summary"]}]}"#,
        ] {
            assert!(!refused(&body, unrelated), "{unrelated}");
        }
    }

    #[test]
    fn no_summary_for_disabled_reasoning_or_after_a_summary_only_refusal() {
        let provider =
            ResponsesProvider::from_config(ProviderConfig::keyless("gpt-5", "http://localhost"));
        assert!(
            provider
                .reasoning("gpt-5", Some("none".into()))
                .unwrap()
                .summary
                .is_none()
        );
        let request = empty_completion_request();
        let body = provider.build_request(&request, true);
        assert!(!body.summary_refused(&ProviderError::HttpError {
            status: 400,
            body: "Unsupported parameter reasoning.effort".into()
        }));
        assert!(!body.summary_refused(&crate::http::map_http_error(
            "local",
            500,
            "reasoning.summary".into(),
            None
        )));
        assert!(!body.summary_refused(&ProviderError::HttpError {
            status: 422,
            body: r#"{"detail":[{"loc":["body","input"],"input":"unsupported reasoning.summary"}]}"#.into()
        }));
        assert!(body.summary_refused(&ProviderError::HttpError {
            status: 422,
            body: r#"{"detail":[{"loc":["body","reasoning","summary"],"type":"extra_forbidden"}]}"#.into()
        }));
        assert!(body.summary_refused(&ProviderError::HttpError {
            status: 403,
            body: r#"{"error":{"message":"Verify your organisation to generate reasoning summaries."}}"#.into()
        }));
        provider.config.corrections.no_summary.remember("gpt-5");
        assert!(provider.build_request(&request, true).reasoning.is_none());
    }

    #[test]
    fn every_native_level_maps_to_responses_reasoning_effort() {
        use swage_core::Effort;
        let provider = ResponsesProvider::from_config(local_provider_config());
        for (model, level, expected) in [
            ("gpt-5", Effort::Minimal, "minimal"),
            ("gpt-5.1", Effort::Low, "low"),
            ("gpt-5.2-pro", Effort::Medium, "medium"),
            ("gpt-5-pro", Effort::High, "high"),
            ("gpt-5.3-codex", Effort::Xhigh, "xhigh"),
            ("gpt-6.3-astra", Effort::Max, "max"),
            ("gpt-5-pro", Effort::Off, "high"),
            ("gpt-5.4", Effort::Off, "none"),
        ] {
            let request = CompletionRequest {
                model: Some(model.into()),
                effort: Some(swage_core::resolve_effort(
                    level,
                    &provider.effort_capability(model).unwrap(),
                )),
                ..empty_completion_request()
            };
            let body = serde_json::to_value(provider.build_request(&request, false)).unwrap();
            assert_eq!(body["reasoning"]["effort"], expected);
            if expected == "none" {
                assert!(body["reasoning"].get("summary").is_none());
            } else {
                assert_eq!(body["reasoning"]["summary"], "auto");
            }
            assert!(body["reasoning"].get("context").is_none());
        }
    }

    #[test]
    fn build_request_omits_reasoning_when_no_effort_is_configured() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let body = serde_json::to_value(provider.build_request(&empty_completion_request(), false))
            .unwrap();
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn build_request_maps_max_tokens_to_max_output_tokens() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let request = CompletionRequest {
            max_tokens: Some(2048),
            ..empty_completion_request()
        };
        let body = serde_json::to_value(provider.build_request(&request, false)).unwrap();
        assert_eq!(body["max_output_tokens"], 2048);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn build_request_flattens_tools_and_sets_auto_choice() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let request = CompletionRequest {
            tool_definitions: vec![serde_json::json!({
                "name": "ping",
                "description": "Echoes the input value",
                "parameters": {
                    "type": "object",
                    "properties": { "value": { "type": "string" } },
                    "required": ["value"]
                }
            })],
            ..empty_completion_request()
        };
        let body = serde_json::to_value(provider.build_request(&request, false)).unwrap();
        // Flattened: name at the tool's top level, no nested `function` object.
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "ping");
        assert!(body["tools"][0].get("function").is_none());
        assert_eq!(body["tool_choice"], "auto");
    }

    /// A strict function would have the model fill in every property, so
    /// an optional argument is sent with a value the model made up and two
    /// arguments that exclude one another arrive together. Each tool is sent
    /// as not strict, with only its own required properties required.
    #[test]
    fn build_request_sends_each_tool_as_not_strict_with_its_own_required_fields() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let request = CompletionRequest {
            tool_definitions: vec![serde_json::json!({
                "name": "file_read",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "minimum": 1 },
                        "offset_bytes": { "type": "integer", "minimum": 0 }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            })],
            ..empty_completion_request()
        };
        let body = serde_json::to_value(provider.build_request(&request, false)).unwrap();
        let tool = &body["tools"][0];
        assert_eq!(tool["strict"], false);
        assert_eq!(tool["parameters"]["required"], serde_json::json!(["path"]));
        assert_eq!(
            tool["parameters"]["properties"]["start_line"]["type"], "integer",
            "an optional argument keeps its own type, not one widened to null"
        );
    }

    #[test]
    fn build_request_sets_stream_flag_only_when_streaming() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let non_streaming =
            serde_json::to_value(provider.build_request(&empty_completion_request(), false))
                .unwrap();
        assert!(non_streaming.get("stream").is_none());
        let streaming =
            serde_json::to_value(provider.build_request(&empty_completion_request(), true))
                .unwrap();
        assert_eq!(streaming["stream"], true);
    }

    #[test]
    fn build_request_uses_model_from_request_when_present() {
        let provider = ResponsesProvider::from_config(ProviderConfig::new(
            "key",
            "default-model",
            "http://localhost",
        ));
        let request = CompletionRequest {
            model: Some("custom-model".into()),
            ..empty_completion_request()
        };
        let body = provider.build_request(&request, false);
        assert_eq!(body.model, "custom-model");
    }

    #[test]
    fn the_request_destination_is_the_responses_url() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let destination = provider.provider_request_destination(&empty_completion_request(), true);
        assert_eq!(
            destination.map(|d| d.url).as_deref(),
            Some("http://localhost/responses")
        );
    }

    #[test]
    fn provider_request_snapshot_names_the_responses_protocol_and_register() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let snapshot = provider.provider_request_snapshot(&empty_completion_request(), true);
        assert_eq!(snapshot["provider"], "openai");
        assert_eq!(snapshot["protocol"], "responses");
        assert_eq!(snapshot["stream"], true);
        let register = serde_json::to_string(&snapshot["divergences"]).unwrap();
        // The register pins each omission from the native shape and its
        // permitted category — a stale register must fail here, not pass on
        // mere non-emptiness.
        for cited in [
            "client_metadata",
            "prompt_cache_key",
            "reasoning.context",
            "additional_tools",
        ] {
            assert!(register.contains(cited), "register omits {cited}");
        }
        for category in ["vendor_dynamic_context", "vendor_tool_material"] {
            assert!(register.contains(category), "register omits {category}");
        }
    }

    #[test]
    fn gateway_names_keep_their_route_and_request_the_same_reasoning() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        for (model, reasons, levels) in [
            ("openai/gpt-5.5", true, true),
            ("openai/gpt-6.2-sol", true, true),
            ("openai/o3", true, true),
            ("openai/gpt-6", true, false),
            ("openai/o1-mini", true, false),
            ("openai/gpt-4o", false, false),
            ("another/gpt-5.5", false, false),
        ] {
            let request = CompletionRequest {
                model: Some(model.into()),
                ..empty_completion_request()
            };
            let body = provider.provider_request_snapshot(&request, true);
            let body = &body["body"];
            assert_eq!(body["model"], model);
            assert_eq!(
                provider.effort_capability(model).is_some(),
                levels,
                "{model}"
            );
            if reasons {
                assert_eq!(body["reasoning"], serde_json::json!({"summary":"auto"}));
                assert_eq!(
                    body["include"],
                    serde_json::json!(["reasoning.encrypted_content"])
                );
            } else {
                assert!(body.get("reasoning").is_none());
                assert!(body.get("include").is_none());
            }
        }
    }

    /// A reasoning model is asked for its reasoning's encrypted content, the
    /// one form a later request can send back with nothing stored
    /// vendor-side; a model that does not reason is not.
    #[test]
    fn a_reasoning_model_is_asked_for_encrypted_reasoning() {
        let provider = ResponsesProvider::from_config(local_provider_config());
        let reasoning_model = CompletionRequest {
            model: Some("gpt-5.6-sol".into()),
            ..empty_completion_request()
        };
        let body = serde_json::to_value(provider.build_request(&reasoning_model, true)).unwrap();
        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );
        assert_eq!(body["store"], false);

        let with_effort = CompletionRequest {
            effort: Some(swage_core::resolve_effort(
                swage_core::Effort::Low,
                &provider.effort_capability("gpt-5.5").unwrap(),
            )),
            ..empty_completion_request()
        };
        let body = serde_json::to_value(provider.build_request(&with_effort, true)).unwrap();
        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );

        let body = serde_json::to_value(provider.build_request(&empty_completion_request(), true))
            .unwrap();
        assert!(body.get("include").is_none());
    }

    /// A model the gateway does not know to reason is asked for its
    /// reasoning once it is set to have it sent back, and a known reasoning
    /// model set to have none sent back is not asked.
    #[test]
    fn the_setting_decides_whether_reasoning_is_asked_for() {
        let unknown = CompletionRequest {
            model: Some("house-reasoner".into()),
            ..empty_completion_request()
        };
        let known = CompletionRequest {
            model: Some("gpt-5.6-sol".into()),
            ..empty_completion_request()
        };
        let include = |replay, request: &CompletionRequest| {
            let provider = ResponsesProvider::from_config(
                local_provider_config().with_reasoning_replay(replay),
            );
            serde_json::to_value(provider.build_request(request, true)).unwrap()["include"].clone()
        };
        let asked = serde_json::json!(["reasoning.encrypted_content"]);
        assert_eq!(
            include(Some(ReasoningReplay::EveryRequest), &unknown),
            asked
        );
        assert_eq!(include(Some(ReasoningReplay::ToolRounds), &unknown), asked);
        assert!(include(None, &unknown).is_null());
        assert!(include(Some(ReasoningReplay::Off), &known).is_null());
    }

    /// The image a tool result carries goes in its function call's output,
    /// after the result's text, for a model that reads images; for one that
    /// reads none the output stays text.
    #[test]
    fn a_tool_result_image_goes_in_the_function_call_output() {
        use crate::test_support::{RESULT_IMAGE, tool_result_image_body};
        let read = tool_result_image_body(ResponsesProvider::from_config, true);
        let output = read["input"]
            .as_array()
            .expect("input")
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .expect("the call's output")["output"]
            .clone();
        let parts = output.as_array().expect("text and image parts");
        assert_eq!(parts[0]["type"], "input_text");
        assert_eq!(
            parts[1],
            serde_json::json!({
                "type": "input_image",
                "image_url": format!("data:image/png;base64,{RESULT_IMAGE}"),
            })
        );
        assert_eq!(parts.len(), 2);
        let unread = tool_result_image_body(ResponsesProvider::from_config, false);
        assert!(!unread.to_string().contains(RESULT_IMAGE));
    }

    /// Reasoning a step supplied opens its assistant message as a reasoning
    /// item of its own, its text a `reasoning_text` part, where the model
    /// accepts supplied reasoning, in the request the inspector shows;
    /// otherwise the message goes as it would with none.
    #[test]
    fn supplied_reasoning_goes_as_a_reasoning_text_item_where_accepted() {
        use crate::test_support::{SUPPLIED, supplied_reasoning_body};
        let accepted = supplied_reasoning_body(ResponsesProvider::from_config, true);
        assert_eq!(
            accepted["input"][1],
            serde_json::json!({
                "type": "reasoning",
                "summary": [],
                "content": [{ "type": "reasoning_text", "text": SUPPLIED }],
            })
        );
        assert_eq!(accepted["input"][2]["role"], "assistant");
        let refused = supplied_reasoning_body(ResponsesProvider::from_config, false);
        assert_eq!(refused["input"][1]["role"], "assistant");
        assert!(!refused.to_string().contains(SUPPLIED));
    }

    /// The model's own reasoning items go back ahead of the output they led
    /// to, without the id that names nothing stored; another model's,
    /// another provider's, or reasoning in another form, are left out, and a
    /// model set to have none sent back is sent none.
    #[test]
    fn own_reasoning_items_open_the_output_they_led_to() {
        let own = NativeReasoning {
            format: NativeReasoningFormat::OpenaiResponses,
            provider: "house".into(),
            model: "gpt-test".into(),
            item: serde_json::json!({
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "Plan"}],
                "content": [],
                "encrypted_content": "gAAA",
            }),
        };
        let other_model = NativeReasoning {
            model: "gpt-other".into(),
            ..own.clone()
        };
        let other_provider = NativeReasoning {
            provider: "mirror".into(),
            ..own.clone()
        };
        let other_form = NativeReasoning {
            format: NativeReasoningFormat::AnthropicMessages,
            ..own.clone()
        };
        let mut messages = swage_core::build_tool_round_messages_with_reasoning(
            &[ToolCall {
                call_id: "call_1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a"}),
            }],
            &[swage_core::ToolResult {
                call_id: "call_1".into(),
                content: "text".into(),
                is_error: false,
            }],
            "",
            &[own.clone(), other_model, other_provider, other_form],
        );
        messages.push(ChatMessage::new(Role::Assistant, "Done.").with_reasoning(vec![own]));
        let provider = |id: &str, replay| {
            ResponsesProvider::from_config(
                local_provider_config()
                    .with_provider_id(id)
                    .with_reasoning_replay(replay),
            )
        };

        let json = serde_json::to_value(provider("house", None).wire_input(&messages, "gpt-test"))
            .unwrap();
        let reasoning = serde_json::json!({
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "Plan"}],
            "encrypted_content": "gAAA",
        });
        assert_eq!(json[0], reasoning);
        assert_eq!(json[1]["type"], "function_call");
        assert_eq!(json[2]["type"], "function_call_output");
        assert_eq!(json[3], reasoning);
        assert_eq!(json[4]["type"], "message");
        assert_eq!(json.as_array().unwrap().len(), 5);

        for (id, replay, model) in [
            ("house", None, "gpt-third"),
            ("mirror-two", None, "gpt-test"),
            ("house", Some(ReasoningReplay::Off), "gpt-test"),
        ] {
            let elsewhere =
                serde_json::to_value(provider(id, replay).wire_input(&messages, model)).unwrap();
            assert!(
                elsewhere
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| item["type"] != "reasoning"),
                "{id} {model}"
            );
        }
    }

    // --- Output extraction ---

    #[test]
    fn extract_output_collects_text_and_function_calls_and_skips_unknown_items() {
        let items = vec![
            serde_json::json!({ "type": "reasoning", "summary": [] }),
            serde_json::json!({
                "type": "message",
                "role": "assistant",
                "content": [
                    { "type": "output_text", "text": "Hello " },
                    { "type": "output_text", "text": "world" }
                ]
            }),
            serde_json::json!({
                "type": "function_call",
                "call_id": "call_1",
                "name": "search",
                "arguments": "{\"query\":\"rust\"}"
            }),
            serde_json::json!({ "type": "web_search_call", "status": "completed" }),
        ];
        let output = ResponsesProvider::extract_output(&items).expect("valid output");
        assert_eq!(output.text, "Hello world");
        assert_eq!(output.calls.len(), 1);
        assert_eq!(output.calls[0].call_id, "call_1");
        assert_eq!(output.calls[0].arguments["query"], "rust");
    }

    #[test]
    fn extract_output_rejects_malformed_function_call_arguments() {
        let items = vec![serde_json::json!({
            "type": "function_call",
            "call_id": "call_bad",
            "name": "tool",
            "arguments": "not valid json"
        })];
        let error = ResponsesProvider::extract_output(&items)
            .expect_err("malformed arguments must not be substituted");
        assert!(error.contains("malformed arguments"));
        assert!(error.contains("call_bad"));
    }

    #[test]
    fn extract_output_rejects_a_function_call_without_identity() {
        let items = vec![serde_json::json!({
            "type": "function_call",
            "name": "tool",
            "arguments": "{}"
        })];
        let error = ResponsesProvider::extract_output(&items)
            .expect_err("a call without a call_id must not be dropped");
        assert!(error.contains("without a call_id"));
    }

    // --- Finish reason ---

    #[test]
    fn finish_reason_maps_status_and_tool_calls() {
        assert_eq!(
            ResponsesProvider::finish_reason(Some("completed"), None, false, false).unwrap(),
            FinishReason::Stop
        );
        assert_eq!(
            ResponsesProvider::finish_reason(
                Some("incomplete"),
                Some("max_output_tokens"),
                false,
                false
            )
            .unwrap(),
            FinishReason::Length
        );
        assert_eq!(
            ResponsesProvider::finish_reason(
                Some("incomplete"),
                Some("content_filter"),
                false,
                false
            )
            .unwrap(),
            FinishReason::ContentFilter
        );
        assert_eq!(
            ResponsesProvider::finish_reason(Some("completed"), None, true, false).unwrap(),
            FinishReason::ToolUse
        );
        assert_eq!(
            ResponsesProvider::finish_reason(None, None, false, false).unwrap(),
            FinishReason::Unknown
        );
        assert_eq!(
            ResponsesProvider::finish_reason(Some("completed"), None, false, true).unwrap(),
            FinishReason::Refusal
        );
    }

    /// A completed response whose message is a refusal content part is a
    /// refusal, with the refusal's words as its text — whole and streamed.
    #[test]
    fn a_refusal_content_part_is_a_refusal_carrying_its_words() {
        let output = serde_json::json!([{ "type": "message", "role": "assistant",
            "content": [{ "type": "refusal", "refusal": "Provider policy: no." }] }]);
        let extracted =
            ResponsesProvider::extract_output(output.as_array().unwrap()).expect("valid output");
        assert_eq!(extracted.text, "Provider policy: no.");
        assert!(extracted.refused);

        let mut saw = SeenOutput::default();
        let delta = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.refusal.delta",
                r#"{"delta":"Provider policy: no."}"#,
            ),
            &mut saw,
        );
        assert!(
            matches!(&delta[..], [StreamChunk::Delta { content }] if content == "Provider policy: no.")
        );
        let completed = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.completed",
                &serde_json::json!({ "response": { "status": "completed", "output": output } })
                    .to_string(),
            ),
            &mut saw,
        );
        assert!(matches!(
            completed.last(),
            Some(StreamChunk::Done {
                finish_reason: Some(FinishReason::Refusal)
            })
        ));
    }

    // --- Streaming event parsing ---

    fn event(kind: &str, data: &str) -> SseEvent {
        SseEvent {
            event_type: Some(kind.to_string()),
            data: data.to_string(),
        }
    }

    /// A finished reasoning item is kept whole for the provider and model
    /// the request went to; other finished items are not reasoning to keep.
    #[test]
    fn a_finished_reasoning_item_is_kept_for_the_requested_model() {
        let item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [],
            "encrypted_content": "gAAA",
        });
        let done = event(
            "response.output_item.done",
            &serde_json::json!({"type": "response.output_item.done", "item": item}).to_string(),
        );
        let origin = local_provider_config()
            .with_provider_id("house")
            .reasoning_origin(ADAPTER, "gpt-test");
        assert_eq!(
            ResponsesProvider::native_reasoning_chunk(&done, &origin),
            Some(StreamChunk::NativeReasoning(NativeReasoning {
                format: NativeReasoningFormat::OpenaiResponses,
                provider: "house".into(),
                model: "gpt-test".into(),
                item,
            }))
        );

        let message = event(
            "response.output_item.done",
            r#"{"item":{"type":"message","role":"assistant","content":[]}}"#,
        );
        assert_eq!(
            ResponsesProvider::native_reasoning_chunk(&message, &origin),
            None
        );
    }

    #[test]
    fn parse_stream_output_text_delta() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event("response.output_text.delta", r#"{"delta":"Hello"}"#),
            &mut saw,
        );
        assert!(
            matches!(chunks.as_slice(), [StreamChunk::Delta { content }] if content == "Hello")
        );
    }

    #[test]
    fn parse_stream_reasoning_summary_delta() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.reasoning_summary_text.delta",
                r#"{"delta":"thinking"}"#,
            ),
            &mut saw,
        );
        assert!(matches!(
            chunks.as_slice(),
            [StreamChunk::Reasoning { content, details: None }] if content == "thinking"
        ));
    }

    #[test]
    fn parse_stream_completed_function_call_item_emits_tool_use() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.output_item.done",
                r#"{"item":{"type":"function_call","call_id":"call_1","name":"search","arguments":"{\"query\":\"rust\"}"}}"#,
            ),
            &mut saw,
        );
        assert!(saw.tool_call);
        assert!(matches!(
            chunks.as_slice(),
            [StreamChunk::ToolUseAt {call: ToolCall { call_id, name, arguments }, ..}]
                if call_id == "call_1" && name == "search" && arguments["query"] == "rust"
        ));
    }

    #[test]
    fn parse_stream_malformed_function_call_item_reports_an_error() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.output_item.done",
                r#"{"item":{"type":"function_call","call_id":"call_1","name":"search","arguments":"{broken"}}"#,
            ),
            &mut saw,
        );
        assert!(!saw.tool_call);
        assert!(matches!(
            chunks.as_slice(),
            [StreamChunk::Error { message }] if message.contains("malformed arguments")
        ));
    }

    #[test]
    fn parse_stream_non_function_item_done_is_ignored() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.output_item.done",
                r#"{"item":{"type":"message","content":[]}}"#,
            ),
            &mut saw,
        );
        assert!(chunks.is_empty());
        assert!(!saw.tool_call);
    }

    #[test]
    fn parse_stream_completed_emits_usage_then_done_with_stop() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.completed",
                r#"{"response":{"status":"completed","usage":{"input_tokens":10,"output_tokens":5}}}"#,
            ),
            &mut saw,
        );
        assert!(matches!(
            chunks.as_slice(),
            [
                StreamChunk::Usage(usage),
                StreamChunk::Done { finish_reason: Some(FinishReason::Stop) }
            ] if usage.input_tokens == Some(10) && usage.output_tokens == Some(5)
        ));
    }

    #[test]
    fn parse_stream_completed_after_tool_call_finishes_with_tool_use() {
        let mut saw = SeenOutput {
            tool_call: true,
            ..Default::default()
        };
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.completed",
                r#"{"response":{"status":"completed"}}"#,
            ),
            &mut saw,
        );
        assert!(matches!(
            chunks.as_slice(),
            [StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse)
            }]
        ));
    }

    #[test]
    fn parse_stream_incomplete_maps_max_output_tokens_to_length() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.incomplete",
                r#"{"response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
            ),
            &mut saw,
        );
        assert!(matches!(
            chunks.last(),
            Some(StreamChunk::Done {
                finish_reason: Some(FinishReason::Length)
            })
        ));
    }

    #[test]
    fn parse_stream_failed_reports_the_error() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.failed",
                r#"{"response":{"status":"failed","error":{"message":"quota exhausted"}}}"#,
            ),
            &mut saw,
        );
        assert!(matches!(
            chunks.as_slice(),
            [StreamChunk::Error { message }] if message == "quota exhausted"
        ));
    }

    #[test]
    fn parse_stream_failed_keeps_the_usage_it_reports() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event(
                "response.failed",
                r#"{"response":{"status":"failed","error":{"message":"server error"},"usage":{"input_tokens":17,"output_tokens":3}}}"#,
            ),
            &mut saw,
        );
        assert!(matches!(
            chunks.as_slice(),
            [StreamChunk::Usage(usage), StreamChunk::Error { message }]
                if usage.input_tokens == Some(17) && usage.output_tokens == Some(3) && message == "server error"
        ));
    }

    #[test]
    fn parse_stream_error_event_reports_the_message() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event("error", r#"{"message":"bad request"}"#),
            &mut saw,
        );
        assert!(matches!(
            chunks.as_slice(),
            [StreamChunk::Error { message }] if message == "bad request"
        ));
    }

    #[test]
    fn parse_stream_unknown_event_kinds_are_ignored() {
        let mut saw = SeenOutput::default();
        for kind in [
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.function_call_arguments.delta",
            "response.content_part.added",
        ] {
            assert!(
                ResponsesProvider::parse_stream_event_chunks(ADAPTER, &event(kind, "{}"), &mut saw)
                    .is_empty(),
                "{kind} should be ignored"
            );
        }
    }

    #[test]
    fn parse_stream_malformed_payload_reports_parse_error() {
        let mut saw = SeenOutput::default();
        let chunks = ResponsesProvider::parse_stream_event_chunks(
            ADAPTER,
            &event("response.output_text.delta", "{not-json"),
            &mut saw,
        );
        assert!(matches!(
            chunks.as_slice(),
            [StreamChunk::Error { message }]
                if message.contains("failed to parse Responses SSE payload")
        ));
    }

    #[test]
    fn parse_stream_untyped_event_is_ignored() {
        let mut saw = SeenOutput::default();
        let untyped = SseEvent {
            event_type: None,
            data: r#"{"delta":"x"}"#.into(),
        };
        assert!(
            ResponsesProvider::parse_stream_event_chunks(ADAPTER, &untyped, &mut saw).is_empty()
        );
    }

    // --- Response deserialisation ---

    #[test]
    fn deserialise_response_with_message_and_usage() {
        let json = r#"{
            "status": "completed",
            "output": [
                { "type": "message", "role": "assistant",
                  "content": [{ "type": "output_text", "text": "Hello!" }] }
            ],
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        }"#;
        let response: ResponsesResponse = serde_json::from_str(json).unwrap();
        let output = ResponsesProvider::extract_output(&response.output).expect("valid output");
        assert_eq!(output.text, "Hello!");
        assert!(output.calls.is_empty());
        assert_eq!(response.usage.unwrap().input_tokens, Some(10));
    }

    #[test]
    fn deserialise_response_without_usage() {
        let json = r#"{ "status": "completed", "output": [] }"#;
        let response: ResponsesResponse = serde_json::from_str(json).unwrap();
        assert!(response.usage.is_none());
    }

    // --- The provider's account of a streamed reply ---

    async fn forwarded(events: Vec<Result<SseEvent, ProviderError>>) -> Vec<StreamChunk> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let end = forward_responses_stream(
            StreamResponseMetadata {
                wrapped: None,
                status: 200,
                request_id: Some("req_fixture".to_owned()),
            },
            local_provider_config().reasoning_origin(ADAPTER, "gpt-test"),
            futures::stream::iter(events),
            &tx,
        )
        .await
        .unwrap();
        tx.send(end.terminal).unwrap();
        drop(tx);
        let mut chunks = Vec::new();
        while let Some(chunk) = rx.recv().await {
            chunks.push(chunk);
        }
        chunks
    }

    /// A repeatable run of choices.
    struct Choices(u64);

    impl Choices {
        fn of(&mut self, sides: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from((self.0 >> 33) % sides as u64).unwrap()
        }
    }

    /// One call of a made-up reply, and how the stream tells of it: each event
    /// names it by its id, by its place or by both, as it happens.
    struct ToldCall {
        id: &'static str,
        place: usize,
        item: Value,
        events: Vec<Value>,
    }

    impl ToldCall {
        fn tell(&mut self, choices: &mut Choices, kind: &str, field: &str, said: Value) {
            let mut event = serde_json::json!({"type": format!("response.{kind}"), field: said});
            let by = choices.of(3);
            if by != 0 {
                event["output_index"] = self.place.into();
            }
            // This one can say which call it is of, and need not.
            if field == "arguments" {
                for also in ["name", "call_id"] {
                    if choices.of(2) == 0 {
                        event[also] = self.item[also].clone();
                    }
                }
            }
            if by != 1 {
                if field == "item" {
                    event["item"]["id"] = self.id.into();
                } else {
                    event["item_id"] = self.id.into();
                }
            }
            self.events.push(event);
        }

        /// Whether the stream says all of the call, if not all in one place.
        fn is_whole(&self) -> bool {
            let has = |field: &str| self.events.iter().any(|event| !event[field].is_null());
            has("item") && (has("delta") || has("arguments"))
                || self
                    .events
                    .iter()
                    .any(|event| event["type"] == "response.output_item.done")
        }

        /// Tell of the call in some of the ways there are. An account of its
        /// finished arguments is `said_as` where that is given.
        fn tell_all(&mut self, choices: &mut Choices, said_as: Option<&str>) {
            let arguments = self.item["arguments"].as_str().unwrap().to_owned();
            if choices.of(4) != 0 {
                let mut opened = self.item.clone();
                opened["arguments"] = "".into();
                self.tell(choices, "output_item.added", "item", opened.clone());
                // It can be opened again, with as much said of it or less.
                if choices.of(3) == 0 {
                    for field in ["name", "call_id"] {
                        if choices.of(3) == 0 {
                            opened.as_object_mut().unwrap().remove(field);
                        }
                    }
                    self.tell(choices, "output_item.added", "item", opened);
                }
            }
            let pieces = match choices.of(4) {
                0 => vec![],
                1 => vec![arguments.as_str()],
                2 => vec![&arguments[..1], &arguments[1..]],
                // What is inside can look like the whole.
                _ => {
                    let inside = arguments[1..].find('{').map_or(1, |at| at + 1);
                    let end = arguments.len() - 1;
                    vec![
                        &arguments[..inside],
                        &arguments[inside..end],
                        &arguments[end..],
                    ]
                }
            };
            for piece in pieces {
                let kind = "function_call_arguments.delta";
                self.tell(choices, kind, "delta", piece.into());
            }
            let finished = said_as.unwrap_or(&arguments);
            let ending = choices.of(4);
            if ending == 1 || ending == 3 || said_as.is_some() {
                let kind = "function_call_arguments.done";
                self.tell(choices, kind, "arguments", finished.into());
            }
            if ending >= 2 {
                let mut item = self.item.clone();
                item["arguments"] = finished.into();
                self.tell(choices, "output_item.done", "item", item);
            }
        }
    }

    /// A server can name a call by its id in one event and by its place in
    /// the next. However the two are mixed, and however alike the calls are,
    /// the final output tells them apart: each is given once, with its own
    /// arguments. Where the finished arguments the stream gave are not those
    /// of the output, the reply fails. The order it ends with is that of the
    /// output. Without that output, or with an empty one, nothing is given that
    /// the stream did not ask for, as long as it told all of each call, and a
    /// call that is the only one is given. Calls that are not alike are given in
    /// full or the reply fails, in the order of any places the stream gave, and
    /// an output that lists some of them loses none of the others.
    #[tokio::test]
    async fn calls_named_by_id_and_by_place_are_each_given_once() {
        const IN: &str = r#"{"x":{}}"#;
        let alike = [
            [("w", "{}"), ("w", "{}"), ("w", "{}")],
            [("w", "{}"), ("w", r#"{"x":1}"#), ("w", "{}")],
            [("v", "{}"), ("w", "{}"), ("w", r#"{"x":1}"#)],
            [("v", IN), ("w", "{}"), ("w", IN)],
            [("u", r#"{"x":1}"#), ("v", "{}"), ("w", IN)],
        ];
        let mut choices = Choices(1);
        for round in 0..2000 {
            let first_place = [0, 0, 3][choices.of(3)];
            let count = 1 + choices.of(3);
            let wrong = (round % 4 == 0).then(|| choices.of(count));
            let kind = choices.of(alike.len());
            let mut calls: Vec<ToldCall> = alike[kind][..count]
                .iter()
                .enumerate()
                .map(|(at, (call_id, arguments))| ToldCall {
                    id: ["item_b", "item_c", "item_d"][at],
                    place: first_place + at,
                    item: serde_json::json!({"type": "function_call", "call_id": call_id,
                        "name": "write", "arguments": arguments}),
                    events: Vec::new(),
                })
                .collect();
            let mut output = Vec::new();
            for (at, call) in calls.iter_mut().enumerate() {
                call.tell_all(
                    &mut choices,
                    (wrong == Some(at)).then_some(r#"{"other":1}"#),
                );
                let mut item = call.item.clone();
                if choices.of(3) != 0 {
                    item["id"] = call.id.into();
                }
                output.push(item);
            }
            let mut some = output.clone();
            some.retain(|_| choices.of(2) == 0);
            let in_order: Vec<String> = output
                .iter()
                .map(|item| {
                    format!(
                        "{} {}",
                        item["call_id"],
                        item["arguments"].as_str().unwrap()
                    )
                })
                .collect();
            let mut asked = in_order.clone();
            asked.sort();
            // What comes before the calls is listed or left out.
            if choices.of(2) == 0 {
                let message = serde_json::json!({"type": "message", "content": []});
                output.splice(0..0, vec![message; first_place]);
            }
            let whole = calls.iter().all(ToldCall::is_whole);
            let unlike = kind == 4 && whole && wrong.is_none();
            let mixed = choices.of(2) == 0;
            // The stream can say of each call which place its id has. Where it
            // gives those apart, the calls are in order if it tells them so.
            let tied = |event: &Value| {
                !event["item_id"].is_null() || !event["item"]["id"].is_null() || !mixed
            };
            let all_placed = calls.iter().all(|call| {
                let mut events = call.events.iter();
                events.any(|event| !event["output_index"].is_null() && tied(event))
            });
            let mut told: Vec<_> = calls
                .into_iter()
                .map(|call| call.events.into_iter())
                .collect();
            let mut events = Vec::new();
            while told.iter().any(|left| left.len() > 0) {
                let next = if mixed {
                    choices.of(count)
                } else {
                    told.iter().position(|left| left.len() > 0).unwrap()
                };
                events.extend(told[next].next());
            }

            let mut unlisted = None;
            for (end, listed) in [
                (Some(output), true),
                (None, false),
                (Some(Vec::new()), false),
                (Some(some), false),
            ] {
                let mut response = serde_json::json!({"status": "completed"});
                let in_part = !listed && end.as_ref().is_some_and(|output| !output.is_empty());
                if let Some(output) = end {
                    response["output"] = output.into();
                }
                let end = serde_json::json!({"type": "response.completed", "response": response});
                let frames = events.iter().chain([&end]);
                let chunks = forwarded(
                    frames
                        .map(|frame| Ok(event(frame["type"].as_str().unwrap(), &frame.to_string())))
                        .collect(),
                )
                .await;
                let mut places = BTreeMap::new();
                let mut calls = Vec::new();
                for chunk in &chunks {
                    match chunk {
                        StreamChunk::ToolOrder { calls } => {
                            places = calls.iter().map(|call| (call.index, call.place)).collect();
                        }
                        StreamChunk::ToolUseAt { index, call, .. } => {
                            calls.push((*index, format!("{:?} {}", call.call_id, call.arguments)));
                        }
                        _ => {}
                    }
                }
                calls.sort_by_key(|(index, _)| *places.get(index).unwrap_or(index));
                let mut given: Vec<String> = calls.into_iter().map(|(_, call)| call).collect();
                let ordered = given == in_order;
                given.sort();
                let done = matches!(chunks.last(), Some(StreamChunk::Done { .. }));
                let context = || format!("{events:#?} {end:#} {given:?} {:?}", chunks.last());
                if listed {
                    assert_eq!(done, wrong.is_none(), "{}", context());
                }
                if listed && done {
                    assert_eq!(given, asked, "{}", context());
                    assert!(ordered, "{} {places:?}", context());
                }
                if unlike && done {
                    assert_eq!(given, asked, "{}", context());
                    assert!(ordered || !all_placed, "{} {places:?}", context());
                }
                if in_part && unlike && unlisted.as_ref().is_some_and(|(done, _)| *done) {
                    assert!(done, "{}", context());
                }
                if !listed && !in_part {
                    if count == 1 && whole && wrong.is_none() {
                        assert!(done && given == asked, "{}", context());
                    }
                    let same = unlisted.get_or_insert_with(|| (done, given.clone()));
                    assert_eq!(*same, (done, given.clone()), "{}", context());
                }
                if wrong.is_none() && (listed || whole) {
                    let mut left = asked.clone();
                    for call in &given {
                        let at = left.iter().position(|one| one == call);
                        left.remove(at.unwrap_or_else(|| panic!("{}", context())));
                    }
                }
            }
        }
    }

    fn item_event(kind: &str, output_index: u64, item: Value) -> SseEvent {
        event(
            kind,
            &serde_json::json!({"type": kind, "output_index": output_index, "item": item})
                .to_string(),
        )
    }

    fn item_done(output_index: u64, item: Value) -> SseEvent {
        item_event("response.output_item.done", output_index, item)
    }

    fn delta(kind: &str, output_index: u64, text: &str) -> SseEvent {
        event(
            kind,
            &serde_json::json!({"type": kind, "output_index": output_index, "delta": text})
                .to_string(),
        )
    }

    fn witness_of(chunks: &[StreamChunk]) -> &ProviderResponseWitness {
        chunks
            .iter()
            .rev()
            .find_map(|chunk| match chunk {
                StreamChunk::ProviderResponseWitness(witness) => Some(witness),
                _ => None,
            })
            .expect("the stream carries the provider's account")
    }

    #[tokio::test]
    async fn summary_parts_are_paragraphs_live_and_when_reopened() {
        let texts = [
            "**Reading**\n\nOne.",
            "**Planning**\n\nTwo.",
            "Three.",
            "Four.",
        ];
        let item = serde_json::json!({
            "type":"reasoning",
            "summary": texts.map(|text| serde_json::json!({"type":"summary_text","text":text})),
        });
        let expected = texts.join("\n\n");
        let origin = local_provider_config().reasoning_origin(ADAPTER, "gpt-5");
        let kept = origin.keep(NativeReasoningFormat::OpenaiResponses, item.clone());
        assert_eq!(crate::recorded_reasoning(&kept), expected);
        let add = |index| {
            event(
                "response.reasoning_summary_part.added",
                &serde_json::json!({"output_index":0,"summary_index":index}).to_string(),
            )
        };
        let fragment = |index, text| {
            event(
                "response.reasoning_summary_text.delta",
                &serde_json::json!({"output_index":0,"summary_index":index,"delta":text})
                    .to_string(),
            )
        };
        let done = event(
            "response.reasoning_summary_part.done",
            &serde_json::json!({"output_index":0,"summary_index":2,"part":item["summary"][2]})
                .to_string(),
        );
        let end = event(
            "response.completed",
            &serde_json::json!({"response":{
                "status":"completed", "output":[item]
            }})
            .to_string(),
        );
        for events in [
            vec![
                add(0),
                fragment(0, "**Reading**"),
                fragment(0, "\n\nOne."),
                add(1),
                delta("response.reasoning_summary_text.delta", 0, texts[1]),
                done,
                event(
                    "response.reasoning_summary_text.done",
                    r#"{"output_index":0,"summary_index":3,"text":"Four."}"#,
                ),
                item_done(0, item.clone()),
            ],
            vec![
                fragment(0, texts[0]),
                fragment(1, texts[1]),
                item_done(0, item.clone()),
            ],
            vec![item_done(0, item.clone())],
            vec![],
        ] {
            let chunks = forwarded(events.into_iter().chain([end.clone()]).map(Ok).collect()).await;
            let shown = live_summary(&chunks);
            assert_eq!(shown, expected);
        }
    }

    #[tokio::test]
    async fn each_readable_summary_is_delivered_once() {
        let item = |text| {
            serde_json::json!({
                "type":"reasoning",
                "summary":[{"type":"summary_text", "text":text}],
                "encrypted_content":"opaque"
            })
        };
        let response = serde_json::json!({"response":{
            "status":"completed", "output":[item("one"), item("two"), item("three")]
        }});
        let chunks = forwarded(vec![
            Ok(delta("response.reasoning_summary_text.delta", 0, "one")),
            Ok(item_done(0, item("one"))),
            Ok(item_done(1, item("two"))),
            Ok(delta("response.output_text.delta", 3, "Hello")),
            Ok(event("response.completed", &response.to_string())),
        ])
        .await;
        let summaries: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::Reasoning { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(summaries.concat(), "one\n\ntwo\n\nthree");
    }

    #[tokio::test]
    async fn data_only_frames_produce_text_and_a_reply_account() {
        let mut text = delta("response.output_text.delta", 0, "Hello");
        text.event_type = None;
        let mut done = event(
            "response.completed",
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        );
        done.event_type = None;
        let chunks = forwarded(vec![Ok(text), Ok(done)]).await;
        assert!(chunks.iter().any(|chunk| matches!(chunk,
            StreamChunk::Delta { content } if content == "Hello"
        )));
        assert!(matches!(chunks.last(), Some(StreamChunk::Done { .. })));
        let witness = witness_of(&chunks);
        assert_eq!(
            witness.terminal_event.as_deref(),
            Some("response.completed")
        );
        assert_eq!(witness.content_blocks[0].bytes, 5);
    }

    /// A finished reply's record says what the reply held — each kind of
    /// item, how many and how many bytes, a reasoning item among them —
    /// ahead of the outcome, and holds none of the content itself.
    #[tokio::test]
    async fn a_finished_reply_is_accounted_for_without_its_content() {
        let summary = "Weighing the options";
        let encrypted = "gAAAA-opaque-reasoning";
        let text = "The answer is four.";
        let arguments = r#"{"path":"notes.md"}"#;
        let chunks = forwarded(vec![
            Ok(item_done(0, serde_json::json!({
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{"type": "summary_text", "text": summary}],
                "encrypted_content": encrypted,
            }))),
            Ok(delta("response.output_text.delta", 1, text)),
            Ok(item_done(1, serde_json::json!({
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}],
            }))),
            Ok(item_done(2, serde_json::json!({
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "file_read",
                "status": "completed",
                "arguments": arguments,
            }))),
            Ok(event(
                "response.completed",
                r#"{"response":{"status":"completed","usage":{"input_tokens":21,"output_tokens":9}}}"#,
            )),
        ])
        .await;

        let witness = witness_of(&chunks);
        assert_eq!(witness.http_status, 200);
        assert_eq!(witness.request_id.as_deref(), Some("req_fixture"));
        assert_eq!(
            witness.terminal_event.as_deref(),
            Some("response.completed")
        );
        assert_eq!(witness.stop_reason.as_deref(), Some("completed"));
        assert_eq!(witness.usage, Some(swage_core::TokenUsage::new(21, 9)));
        let block = |block_type: &str, bytes: usize| ProviderContentBlockWitness {
            block_type: block_type.to_owned(),
            count: 1,
            bytes: bytes as u64,
        };
        assert_eq!(
            witness.content_blocks,
            vec![
                block("function_call", arguments.len()),
                block("message", text.len()),
                block("reasoning", summary.len() + encrypted.len()),
            ]
        );
        let recorded = serde_json::to_string(witness).unwrap();
        for content in [summary, encrypted, text, arguments] {
            assert!(
                !recorded.contains(content),
                "{content} stays out of the account"
            );
        }
        assert!(matches!(chunks.last(), Some(StreamChunk::Done { .. })));
        let final_witness = chunks
            .iter()
            .rposition(|chunk| matches!(chunk, StreamChunk::ProviderResponseWitness(_)))
            .unwrap();
        let usage = chunks
            .iter()
            .position(|chunk| matches!(chunk, StreamChunk::Usage(_)))
            .unwrap();
        assert!(final_witness < usage);
    }

    /// A reply cut short by its output limit says why in its account.
    #[tokio::test]
    async fn an_incomplete_reply_names_its_reason() {
        let chunks = forwarded(vec![
            Ok(event("response.output_text.delta", r#"{"delta":"Partial"}"#)),
            Ok(event(
                "response.incomplete",
                r#"{"response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
            )),
        ])
        .await;
        let witness = witness_of(&chunks);
        assert_eq!(witness.stop_reason.as_deref(), Some("max_output_tokens"));
        assert_eq!(
            witness.terminal_event.as_deref(),
            Some("response.incomplete")
        );
    }

    /// A stream that ends or breaks before the reply settles still leaves
    /// its account, ahead of the failure.
    #[tokio::test]
    async fn a_stream_that_ends_early_still_leaves_its_account() {
        let reasoning = item_done(
            0,
            serde_json::json!({
                "type": "reasoning",
                "id": "rs_1",
                "summary": [],
                "encrypted_content": "gAAAA",
            }),
        );
        for ending in [
            None,
            Some(ProviderError::Network {
                provider: "openai".to_owned(),
                message: "connection reset".to_owned(),
            }),
        ] {
            let mut events = vec![Ok(reasoning.clone())];
            events.extend(ending.map(Err));
            let chunks = forwarded(events).await;
            let witness = witness_of(&chunks);
            assert_eq!(witness.content_blocks[0].block_type, "reasoning");
            assert!(matches!(
                chunks.last(),
                Some(StreamChunk::Error { .. } | StreamChunk::ProviderAnomaly { .. })
            ));
        }
    }

    /// A wrapped stream whose `[DONE]` comes before the provider's last
    /// word is read on as a known failure's is, so a wrapper's stop in what
    /// follows ends the call in place of the early end.
    #[tokio::test]
    async fn a_wrappers_stop_after_an_early_done_ends_the_call() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let end = forward_responses_stream(
            StreamResponseMetadata {
                wrapped: Some(crate::call_wrapper::WrappedReply::default()),
                status: 200,
                request_id: None,
            },
            local_provider_config().reasoning_origin(ADAPTER, "gpt-test"),
            futures::stream::iter(vec![
                Ok(item_event(
                    "response.output_item.added",
                    0,
                    serde_json::json!({"type": "message", "id": "msg_1", "content": []}),
                )),
                Ok(SseEvent {
                    event_type: None,
                    data: crate::http::END_OF_EVENTS.to_owned(),
                }),
                Err(ProviderError::CallStopped {
                    provider: "openai".to_owned(),
                    reason: "stopped at the reply's end".to_owned(),
                    sent: true,
                    address_refused: false,
                }),
            ]),
            &tx,
        )
        .await
        .unwrap();
        tx.send(end.terminal).unwrap();
        drop(tx);
        let mut chunks = Vec::new();
        while let Some(chunk) = rx.recv().await {
            chunks.push(chunk);
        }
        assert!(
            matches!(chunks.last(), Some(StreamChunk::ProviderCallStopped { message, .. })
                if message.contains("stopped at the reply's end")),
            "{chunks:?}"
        );
    }

    /// A reply cut off part-way through an item still shows the item and
    /// the bytes it had streamed, for its text and for its reasoning alike.
    #[tokio::test]
    async fn an_interrupted_reply_counts_what_it_had_streamed() {
        for (item_type, delta_kind, text) in [
            ("message", "response.output_text.delta", "Partial reply"),
            (
                "reasoning",
                "response.reasoning_summary_text.delta",
                "Considering options",
            ),
            (
                "function_call",
                "response.function_call_arguments.delta",
                r#"{"pa"#,
            ),
        ] {
            let chunks = forwarded(vec![
                Ok(item_event(
                    "response.output_item.added",
                    0,
                    serde_json::json!({"type": item_type, "id": "item_1"}),
                )),
                Ok(delta(delta_kind, 0, text)),
            ])
            .await;
            let witness = witness_of(&chunks);
            assert_eq!(
                witness.content_blocks,
                vec![ProviderContentBlockWitness {
                    block_type: item_type.to_owned(),
                    count: 1,
                    bytes: text.len() as u64,
                }],
                "{item_type}"
            );
            assert!(matches!(
                chunks.last(),
                Some(StreamChunk::ProviderAnomaly { message }) if message.contains("cut off")
            ));
        }
    }

    /// A payload that does not parse ends the reply with its account ahead
    /// of the error, whichever event carried it.
    #[tokio::test]
    async fn a_payload_that_does_not_parse_still_leaves_its_account_first() {
        let broken_call = item_done(
            1,
            serde_json::json!({
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "file_read",
                "arguments": "{broken",
            }),
        );
        let broken_delta = event("response.output_text.delta", "{not json");
        for broken in [broken_call, broken_delta] {
            let chunks = forwarded(vec![
                Ok(delta("response.output_text.delta", 0, "Before")),
                Ok(broken),
                Ok(event(
                    "response.completed",
                    r#"{"response":{"status":"completed"}}"#,
                )),
            ])
            .await;
            let witness = witness_of(&chunks);
            assert!(
                witness
                    .content_blocks
                    .iter()
                    .any(|block| block.block_type == "message" && block.bytes == 6)
            );
            let error = chunks
                .iter()
                .position(|chunk| matches!(chunk, StreamChunk::Error { .. }))
                .expect("the parse failure is reported");
            let last_account = chunks
                .iter()
                .rposition(|chunk| matches!(chunk, StreamChunk::ProviderResponseWitness(_)))
                .unwrap();
            assert!(last_account < error, "the account precedes the failure");
            assert_eq!(error, chunks.len() - 1, "the error settles the reply");
        }
    }
}
