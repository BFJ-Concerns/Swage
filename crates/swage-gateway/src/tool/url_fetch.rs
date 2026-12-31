//! URL fetch tool — fetches what a web address serves and makes it readable.
//!
//! An HTML page is converted to plain text, and JSON and plain text are
//! returned as they are. A picture and a PDF are read as `file_read` reads
//! one, by the same code, from the body the fetch saves. Any other kind of
//! content is refused. What is longer than one result holds is saved whole,
//! and read on from there, so that the rest is of the same answer.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use super::call_limits;
use super::file_read::{OPENING_BYTES, Pages, ReadSelection, Source, pages_in, read_opened};
use super::output_window::{
    OutputWindow, TEXT_ARTIFACT_FIELD, from_place, go_on_in_file, page_of_saved,
};
use super::reading_definitions as wording;
use async_trait::async_trait;
use encoding_rs::{CoderResult, Decoder, Encoding, UTF_8};
use serde_json::{Value, json};
use swage_core::{ToolError, tool_result_reference};
use swage_protocol::client::resource::Resource;
use swage_tool::context::ToolContext;
use swage_tool::tool::AboutOtherTools;
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;

use crate::tool::Tool;
use crate::tool::workspace::{
    create_pending_tool_output_artifact, open_for_read, tool_output_artifact_path,
};

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

pub struct UrlFetchTool {
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

const MAX_REDIRECTS: usize = 10;
const BLOCKED_HOSTNAMES: &[&str] = &["localhost", "metadata.google.internal"];
/// The most of an HTML page that is made readable, in the bytes of its source
/// as decoded. Doing it takes about a hundred times that in memory: a page of
/// 11 MB took 1 GB and six seconds.
const MOST_HTML_BYTES: usize = 8 * 1024 * 1024;

impl Default for UrlFetchTool {
    fn default() -> Self {
        Self {
            timeout: call_limits::WEB_TIMEOUT,
            max_output_bytes: 100_000,
        }
    }
}

#[async_trait]
impl Tool for UrlFetchTool {
    fn continuation_fields(&self) -> &[&str] {
        &["follow_up", "raw_body_follow_up"]
    }

    fn asked_again(&self, field: &str, params: &Value, next: &Value) -> Option<Value> {
        // What a fetch gives again is the readable text, never the source.
        (field == "follow_up")
            .then(|| {
                let places = ["offset_bytes", "page", "page_count", "as_pictures", "part"];
                from_place(params, next, &places)
            })
            .flatten()
    }

    fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        "url_fetch"
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("url"),
        }
    }

    fn description(&self) -> &str {
        "Fetch a web address over HTTP or HTTPS and return what it serves as text, in \
         `output`. An HTML page is reduced to its readable text, plain text and JSON come \
         back as they are, and any other kind of content is refused. The page is taken as \
         served, without running its scripts, so a page that builds itself in the browser \
         comes back with little in it; the `browser_*` tools, where they are offered, read \
         such a page. Fetching an address on this machine or a private network, such as a \
         development server's, asks for its site: you have it at once, or the call asks the \
         person and waits for the answer. The call also checks public sites on the person's \
         `waits_for_yes` list for their permission. Swage's own address is never opened. A \
         redirect is followed, each address it leads to meeting the same checks as the one \
         given, and `final_url` in the result is the address that answered in the end. The \
         call fails, naming the address it stopped at, when a redirect leads to a refused \
         address, when redirects go on too long, or when the last response is not a success. \
         A long response is cut and marked `truncated`. Text and JSON \
         carry on from `next_offset_bytes`; an HTML page does not, but every result names, \
         in `raw_body_artifact_path`, a file holding everything that was fetched, which \
         `file_read` opens. Where there is no address to give, `web_search` finds one."
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[
            super::FILE_READ_OPENS_IT,
            AboutOtherTools {
                tools: &["browser_navigate"],
                text: "; the `browser_*` tools, where they are offered, read \
                    such a page",
            },
            AboutOtherTools {
                tools: &["web_search"],
                text: " Where there is no address to give, `web_search` finds one.",
            },
        ]
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_output_bytes": call_limits::page_schema(),
                "timeout_secs": call_limits::timeout_schema(Some(self.timeout)),
                "url": {
                    "type": "string",
                    "description": "The address to fetch, complete with its `http://` or `https://` scheme."
                },
                "offset_bytes": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Where to carry on a cut text or JSON response: its `next_offset_bytes`, given with the same `url`, which is fetched again. An HTML page cannot be carried on this way."
                },
                "page": {
                    "type": "integer", "minimum": 1,
                    "description": "In a PDF, the first page to read, counting from 1. Omit to start at the first page."
                },
                "page_count": {
                    "type": "integer", "minimum": 1,
                    "description": "In a PDF, the most pages to read, starting at `page`."
                },
                "as_pictures": {
                    "type": "boolean",
                    "description": "In a PDF, true returns the pages as pictures in place of their text."
                },
                "part": wording::part_schema()
            },
            "required": ["url"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        call_limits::page_size(params, self.name(), self.max_output_bytes)?;
        call_limits::timeout(params, self.name(), self.timeout)?;
        ReadSelection::parse(self.name(), params)?;
        if let Some(url) = params["url"].as_str() {
            parse_fetch_url(url, self.name())?;
        }
        Ok(())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let url = params["url"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: "Missing required argument: url".to_owned(),
            })?
            .to_string();
        let selection = ReadSelection::for_call(self.name(), &params, ctx)?;

        let parsed_url = parse_fetch_url(&url, self.name())?;
        let first = self.allow(&parsed_url, &params, ctx).await?;

        let client = fetch_client(&parsed_url).map_err(|message| ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message: format!("Failed to build HTTP client: {message}"),
        })?;

        let call = Self {
            timeout: call_limits::timeout(&params, self.name(), self.timeout)?,
            max_output_bytes: call_limits::page_size(&params, self.name(), self.max_output_bytes)?,
        };
        call.fetch_and_retain(client, (parsed_url, first), selection, &params, ctx)
            .await
            .map_err(ToolError::after_execution)
    }
}

/// The client a fetch of `url` is made with. It follows no redirect
/// itself: [`UrlFetchTool::fetch_response`] follows each, once the address
/// it leads to has met the checks the first did.
fn fetch_client(url: &reqwest::Url) -> Result<reqwest::Client, String> {
    swage_provider::http::build_client_for(url.as_str(), |builder| {
        builder
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!(
                "Swage/",
                env!("CARGO_PKG_VERSION"),
                " (url_fetch tool)"
            ))
    })
}

/// Where an address a run may fetch leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    Public,
    /// This machine or a private network, on a site the run has.
    Private,
}

impl UrlFetchTool {
    /// Public sites are open unless the person listed one to wait for a yes.
    /// A private destination always needs the run's access, and the gateway's
    /// own address is nobody's. Each redirect is a fresh decision.
    async fn allow(
        &self,
        url: &reqwest::Url,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Destination, ToolError> {
        let blocked = private_destination(url, self.name()).await?;
        let gateway = ctx
            .as_any()
            .downcast_ref::<crate::tool_executor::GatewayToolContext>();
        let (Some(access), Some(host)) = (gateway.and_then(|g| g.access()), url.host_str()) else {
            return match blocked {
                Some(private) => Err(self.fetch_error(private.words)),
                None => Ok(Destination::Public),
            };
        };
        let site = Resource::site(host);
        let destination = match blocked {
            None if !access.now().await.waits_for_a_yes(&site) => return Ok(Destination::Public),
            None => Destination::Public,
            Some(private) => {
                let Some(state) = gateway.and_then(|g| g.app_state()) else {
                    return Err(self.fetch_error(private.words));
                };
                if let Some(port) = state.gateway_port {
                    let own = crate::browser::OwnPort::default();
                    own.serve(port);
                    if let Some(refusal) = own.refusal(url).await {
                        return Err(self.fetch_error(refusal));
                    }
                }
                Destination::Private
            }
        };
        let call = crate::turn::NamingCall {
            tool: self,
            arguments: params,
            ctx,
            here: true,
        };
        access.obtain(&[site], call).await?;
        Ok(destination)
    }

    async fn fetch_response(
        &self,
        client: &reqwest::Client,
        (mut url, mut destination): (reqwest::Url, Destination),
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<reqwest::Response, ToolError> {
        let mut deadline = Instant::now() + self.timeout;
        let mut redirects = 0;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let response = client
                .get(url.clone())
                .timeout(remaining)
                .send()
                .await
                .map_err(|error| {
                    let message = if error.is_timeout() {
                        self.timeout_message(&url)
                    } else if error.is_connect() || error.is_request() {
                        format!("Failed to reach {url}: {error}")
                    } else {
                        format!("Request failed for {url}: {error}")
                    };
                    self.fetch_error(message)
                })?;
            if destination == Destination::Public {
                ensure_connected_peer_is_safe(response.remote_addr(), self.name()).map_err(
                    |error| self.fetch_error(format!("Connection to {url} refused: {error}")),
                )?;
            }

            let Some(target) = redirect_target(&response, self.name())? else {
                return Ok(response);
            };
            if redirects == MAX_REDIRECTS {
                return Err(self.fetch_error(format!(
                    "Too many redirects at {url} (limit {MAX_REDIRECTS}); next address: {target}"
                )));
            }
            // A person may be asked about where it leads, and their time is
            // not the fetch's.
            let asked = Instant::now();
            destination = match self.allow(&target, params, ctx).await {
                Ok(destination) => destination,
                Err(refusal @ ToolError::ResourceRefused { .. }) => return Err(refusal),
                Err(error) => {
                    let reason = redirect_refusal_reason(error);
                    return Err(self.fetch_error(format!(
                        "Redirect from {url} to {target} refused: {reason}"
                    )));
                }
            };
            deadline += asked.elapsed();
            url = target;
            redirects += 1;
        }
    }

    fn fetch_error(&self, message: String) -> ToolError {
        ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message,
        }
    }

    fn timeout_message(&self, url: &reqwest::Url) -> String {
        format!("Request timed out after {}s: {url}", self.timeout.as_secs())
    }

    async fn fetch_and_retain(
        &self,
        client: reqwest::Client,
        first: (reqwest::Url, Destination),
        selection: ReadSelection,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        let mut response = self.fetch_response(&client, first, params, ctx).await?;
        let final_url = response.url().to_string();
        let status = response.status();
        if !status.is_success() {
            return Err(self.fetch_error(format!("HTTP {status}: {final_url}")));
        }

        let declared = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let read_failed = |error: reqwest::Error| {
            self.fetch_error(format!(
                "Failed to read response body at {final_url}: {error}"
            ))
        };
        // Enough to tell what it is, before the rest of a body that is
        // refused is fetched.
        let mut opening = Vec::new();
        while (opening.len() as u64) < OPENING_BYTES {
            let Some(chunk) = response.chunk().await.map_err(read_failed)? else {
                break;
            };
            opening.extend_from_slice(&chunk);
        }
        let Some(kind) = BodyKind::of(&declared, &opening) else {
            return Err(self.fetch_error(format!("Unsupported content type: {declared}")));
        };
        if matches!(kind, BodyKind::Html | BodyKind::Text) && selection.is_of_pages() {
            return Err(ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: wording::address_has_no_pages(&final_url),
            });
        }

        // Every body is retained as fetched, whatever its size: the file is
        // what a later knowledge_record captures, so the knowledge base holds
        // the bytes the platform fetched and never the model's retelling.
        let raw = tool_output_artifact_path(ctx, kind.filename());
        let create = async |path: &std::path::Path| {
            create_pending_tool_output_artifact(ctx, path)
                .await
                .map_err(|error| {
                    self.fetch_error(format!("Failed to create raw body artifact: {error}"))
                })
        };
        let write_failed = |error: std::io::Error| {
            self.fetch_error(format!("Failed to write raw body artifact: {error}"))
        };
        let (mut writer, pending) = create(&raw.absolute).await?;
        let mut text = kind.is_text().then(|| {
            let (offset, limit) = match kind {
                BodyKind::Html => (0, MOST_HTML_BYTES),
                _ => (selection.offset(), self.max_output_bytes),
            };
            CapturedBody::new(&declared, offset, limit)
        });
        // The text of a body that is not UTF-8 is saved beside it as it is
        // decoded, since `file_read` goes by the bytes it is shown.
        let own_text = tool_output_artifact_path(ctx, PAGE_TEXT_FILENAME);
        let mut own_writer = match kind {
            BodyKind::Text => Some(create(&own_text.absolute).await?),
            _ => None,
        };
        let mut chunk = Some(bytes::Bytes::from(opening));
        loop {
            let last = chunk.is_none();
            let bytes = chunk.unwrap_or_default();
            writer.write_all(&bytes).await.map_err(write_failed)?;
            if let Some(text) = &mut text {
                let decoded = text.decode(&bytes, last);
                if let Some((writer, _)) = &mut own_writer {
                    writer
                        .write_all(decoded.as_bytes())
                        .await
                        .map_err(write_failed)?;
                }
            }
            if last {
                break;
            }
            chunk = response.chunk().await.map_err(read_failed)?;
        }
        writer.flush().await.map_err(write_failed)?;
        drop(writer);

        let mut value = match (kind, text) {
            (BodyKind::Html, Some(body)) => {
                let (window, text) =
                    html_window(body.window, selection.offset(), self.max_output_bytes).await?;
                let cut = window.broken_off;
                let mut value = page_of_saved(
                    ctx,
                    self.name(),
                    params,
                    window,
                    &text,
                    PAGE_TEXT_FILENAME,
                    String::new(),
                )
                .await?;
                if cut {
                    value["raw_body_follow_up"] = file_read_follow_up(&raw.reported);
                }
                value
            }
            (BodyKind::Text, Some(body)) => {
                let as_served = body.is_as_served();
                let file_read_opens_it = !body.holds_nul;
                let mut value = body
                    .window
                    .result(self.name(), params.clone(), String::new())?;
                if value.get("follow_up").is_some()
                    && file_read_opens_it
                    && let Some((mut writer, pending)) = own_writer
                {
                    if as_served {
                        go_on_in_file(&mut value, &raw.reported, params);
                    } else {
                        writer.flush().await.map_err(write_failed)?;
                        value[TEXT_ARTIFACT_FIELD] = json!(own_text.reported);
                        go_on_in_file(&mut value, &own_text.reported, params);
                        swage_tool::output::keep_with_result(
                            ctx,
                            &format!("/{TEXT_ARTIFACT_FIELD}"),
                            &own_text.reported,
                            move || pending.commit(),
                        );
                    }
                }
                value
            }
            _ => self.read_saved(&raw, &final_url, selection, params).await?,
        };
        let retained = RetainedBody {
            artifact_path: &raw.reported,
            media_type: kind.media_type().unwrap_or(&declared),
            capture: capture_hint(ctx),
        };
        describe_retained_body(&mut value, &retained);
        value["final_url"] = json!(final_url);
        pending.commit();
        Ok(value)
    }

    /// Read a saved picture or PDF as `file_read` does.
    async fn read_saved(
        &self,
        saved: &crate::tool::workspace::ToolOutputArtifactPath,
        url: &str,
        selection: ReadSelection,
        params: &Value,
    ) -> Result<Value, ToolError> {
        let (saved, url, limit) = (saved.clone(), url.to_owned(), self.max_output_bytes);
        let failed = |error: String| self.fetch_error(format!("Failed to read {url}: {error}"));
        let read = {
            let url = url.clone();
            move || {
                let file = open_for_read(&saved.absolute)?;
                let length = file.metadata()?.len();
                let source = Source {
                    tool: "url_fetch",
                    path: &saved.reported,
                    name: &url,
                };
                Ok::<_, std::io::Error>(read_opened(file, length, &source, selection, limit))
            }
        };
        let mut value = tokio::task::spawn_blocking(read)
            .await
            .map_err(|error| failed(error.to_string()))?
            .map_err(|error| failed(error.to_string()))??;
        if let (Some(follow), Some(size)) =
            (value.get_mut("follow_up"), params.get("max_output_bytes"))
        {
            follow["arguments"]["max_output_bytes"] = size.clone();
        }
        Ok(value)
    }
}

/// What a body is read as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    Html,
    Text,
    Pdf,
    /// A picture of this media type.
    Picture(&'static str),
}

/// The name an answer's readable text is saved under.
const PAGE_TEXT_FILENAME: &str = "page-text.txt";

impl BodyKind {
    /// What a body is that opens so. A server's word for a file is often no
    /// more than that it is one, so a picture and a PDF are known by their
    /// own bytes, as in a file.
    fn of(declared: &str, opening: &[u8]) -> Option<Self> {
        // As much as is looked at of a file.
        let opening = &opening[..opening.len().min(OPENING_BYTES as usize)];
        match pages_in(opening) {
            Some(Pages::Pdf) => return Some(Self::Pdf),
            Some(Pages::Picture(kind)) => return Some(Self::Picture(kind.media_type)),
            None => {}
        }
        text_content_type(declared).map(|html| if html { Self::Html } else { Self::Text })
    }

    fn is_text(self) -> bool {
        matches!(self, Self::Html | Self::Text)
    }

    /// What it is by its bytes, where they say.
    fn media_type(self) -> Option<&'static str> {
        match self {
            Self::Html | Self::Text => None,
            Self::Pdf => Some(PDF_MEDIA_TYPE),
            Self::Picture(media_type) => Some(media_type),
        }
    }

    fn filename(self) -> &'static str {
        match self {
            Self::Html => "raw-body.html",
            Self::Text => "raw-body.txt",
            Self::Pdf => "raw-body.pdf",
            Self::Picture("image/png") => "raw-body.png",
            Self::Picture("image/jpeg") => "raw-body.jpg",
            Self::Picture("image/gif") => "raw-body.gif",
            Self::Picture(_) => "raw-body.webp",
        }
    }
}

pub(super) const PDF_MEDIA_TYPE: &str = "application/pdf";

/// The window of an HTML page's readable text a call asks for, and all of
/// that text.
async fn html_window(
    source: OutputWindow,
    offset: usize,
    limit: usize,
) -> Result<(OutputWindow, String), ToolError> {
    let broken_off = source.total_bytes > source.output.len();
    let mut text = tokio::task::spawn_blocking(move || html_to_text(source.output.as_bytes()))
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: "url_fetch".into(),
            message: format!("The page could not be made readable: {error}"),
        })?;
    if broken_off {
        // The line end that closes the page's text would stand between a
        // stored value the page was cut inside and the end.
        text.truncate(text.trim_end().len());
    }
    let mut window = OutputWindow::new(offset, limit);
    window.broken_off = broken_off;
    window.push(&text);
    Ok((window, text))
}

/// Classify the media type separately from its charset.
pub(super) fn text_content_type(header: &str) -> Option<bool> {
    let media_type = header.split(';').next()?.trim();
    let (kind, subtype) = media_type.split_once('/')?;
    if subtype.is_empty()
        || !subtype
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    {
        return None;
    }
    if kind.eq_ignore_ascii_case("text") {
        Some(subtype.eq_ignore_ascii_case("html"))
    } else if kind.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json")
            || subtype.rsplit_once('+').is_some_and(|(name, suffix)| {
                !name.is_empty() && suffix.eq_ignore_ascii_case("json")
            }))
    {
        Some(false)
    } else {
        None
    }
}

/// Resolve a redirect reference against the address that returned it.
fn redirect_target(
    response: &reqwest::Response,
    tool_name: &str,
) -> Result<Option<reqwest::Url>, ToolError> {
    use reqwest::StatusCode;

    let status = response.status();
    if !matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) {
        return Ok(None);
    }
    let from = response.url();
    let failure = |detail| ToolError::ExecutionFailed {
        name: tool_name.to_owned(),
        message: format!("HTTP {status} at {from}: {detail}"),
    };
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .ok_or_else(|| failure("redirect has no Location header".to_owned()))?;
    let location = location
        .to_str()
        .map_err(|_| failure(format!("invalid redirect Location: {location:?}")))?;
    let target = from
        .join(location)
        .map_err(|error| failure(format!("invalid redirect Location {location:?}: {error}")))?;
    ensure_fetch_scheme(&target, tool_name).map_err(|error| {
        let reason = redirect_refusal_reason(error);
        failure(format!("redirect to {target} refused: {reason}"))
    })?;
    Ok(Some(target))
}

fn redirect_refusal_reason(error: ToolError) -> String {
    match error {
        ToolError::ExecutionFailed { message, .. }
        | ToolError::InvalidParameters { message, .. } => message,
        other => other.to_string(),
    }
}

/// What a fetch result says about the body it kept: where the bytes are,
/// what they are, and the one call that captures them.
struct RetainedBody<'a> {
    artifact_path: &'a str,
    media_type: &'a str,
    capture: Option<Value>,
}

/// The knowledge_record call that captures this fetch, when the fetch runs
/// inside a recorded turn (a stored call is what the reference resolves to).
fn capture_hint(ctx: &dyn ToolContext) -> Option<Value> {
    let turn_id = ctx.turn_id()?;
    let call_id = ctx.call_id()?;
    Some(json!({
        "tool": "knowledge_record",
        "arguments": {
            "fetch_call": tool_result_reference(&turn_id.to_string(), call_id, ctx.tool_call_record_id()),
        },
    }))
}

fn describe_retained_body(value: &mut Value, retained: &RetainedBody<'_>) {
    value["raw_body_artifact_path"] = json!(retained.artifact_path);
    value["media_type"] = json!(retained.media_type);
    if let Some(capture) = &retained.capture {
        value["capture"] = capture.clone();
    }
}

fn content_type_encoding(content_type: &str) -> Option<&'static Encoding> {
    let media_type = content_type.trim().parse::<mime::Mime>().ok()?;
    Encoding::for_label_no_replacement(media_type.get_param(mime::CHARSET)?.as_str().as_bytes())
}

// HTML charset declarations belong in the first 1024 bytes. Parse that
// prefix with the same HTML parser used to render the page so comments,
// script text and quoted attribute values cannot masquerade as meta tags.
const HTML_CHARSET_PREFIX_BYTES: usize = 1024;

fn html_meta_encoding(prefix: &[u8]) -> Option<&'static Encoding> {
    fn child(parent: &html2text::Handle, tag: &str) -> Option<html2text::Handle> {
        parent.children.borrow().iter().find(|node| {
            matches!(&node.data, html2text::Element { name, .. } if name.local.as_ref() == tag)
        }).cloned()
    }

    let dom = html2text::config::plain().parse_html(prefix).ok()?;
    let head = child(&child(&dom.document, "html")?, "head")?;
    for node in head.children.borrow().iter() {
        let html2text::Element { name, attrs, .. } = &node.data else {
            continue;
        };
        if name.local.as_ref() != "meta" {
            continue;
        }
        let attrs = attrs.borrow();
        let attr = |name| {
            attrs
                .iter()
                .find(|attr| attr.name.local.as_ref() == name)
                .map(|attr| attr.value.as_ref())
        };
        let encoding = if let Some(charset) = attr("charset") {
            Encoding::for_label_no_replacement(charset.as_bytes())
        } else if attr("http-equiv").is_some_and(|value| value.eq_ignore_ascii_case("content-type"))
        {
            attr("content").and_then(content_type_encoding)
        } else {
            None
        };
        if let Some(encoding) = encoding {
            return Some(
                if encoding == encoding_rs::UTF_16BE || encoding == encoding_rs::UTF_16LE {
                    UTF_8
                } else if encoding == encoding_rs::X_USER_DEFINED {
                    encoding_rs::WINDOWS_1252
                } else {
                    encoding
                },
            );
        }
    }
    None
}

/// Decode the response incrementally, retaining just the requested UTF-8 window
/// and counting the bytes a caller can address across continuations.
struct CapturedBody {
    decoder: Option<Decoder>,
    prefix: Vec<u8>,
    buffer: String,
    window: OutputWindow,
    served_bytes: usize,
    /// Whether any byte had to be replaced.
    replaced: bool,
    /// Whether it holds a NUL, by which `file_read` takes a file for binary.
    holds_nul: bool,
}

impl CapturedBody {
    fn new(content_type: &str, offset: usize, limit: usize) -> Self {
        let decoder = content_type_encoding(content_type)
            .or_else(|| (text_content_type(content_type) != Some(true)).then_some(UTF_8))
            .map(Encoding::new_decoder);
        Self {
            decoder,
            prefix: Vec::new(),
            buffer: String::with_capacity(8192),
            window: OutputWindow::new(offset, limit),
            served_bytes: 0,
            replaced: false,
            holds_nul: false,
        }
    }

    /// Whether the text is, byte for byte, what was served.
    fn is_as_served(&self) -> bool {
        !self.replaced
            && self.served_bytes == self.window.total_bytes
            && self
                .decoder
                .as_ref()
                .is_some_and(|decoder| decoder.encoding() == UTF_8)
    }

    /// Take in the next of the body, answering what text it added.
    fn decode(&mut self, bytes: &[u8], last: bool) -> &str {
        self.served_bytes += bytes.len();
        self.buffer.clear();
        self.take_in(bytes, last);
        self.holds_nul |= self.buffer.contains('\0');
        self.window.push(&self.buffer);
        &self.buffer
    }

    fn take_in(&mut self, bytes: &[u8], last: bool) {
        if self.decoder.is_some() {
            self.decode_bytes(bytes, last);
            return;
        }

        let take = bytes
            .len()
            .min(HTML_CHARSET_PREFIX_BYTES - self.prefix.len());
        let (prefix, rest) = bytes.split_at(take);
        self.prefix.extend_from_slice(prefix);
        if self.prefix.len() < HTML_CHARSET_PREFIX_BYTES && !last {
            return;
        }
        let prefix = std::mem::take(&mut self.prefix);
        let encoding = Encoding::for_bom(&prefix)
            .map(|(encoding, _)| encoding)
            .or_else(|| html_meta_encoding(&prefix))
            .unwrap_or(UTF_8);
        self.decoder = Some(encoding.new_decoder());
        self.decode_bytes(&prefix, false);
        self.decode_bytes(rest, last);
    }

    fn decode_bytes(&mut self, mut bytes: &[u8], last: bool) {
        let decoder = self.decoder.as_mut().expect("body encoding is selected");
        loop {
            let (result, read, replaced) = decoder.decode_to_string(bytes, &mut self.buffer, last);
            self.replaced |= replaced;
            if result == CoderResult::InputEmpty {
                break;
            }
            bytes = &bytes[read..];
            self.buffer.reserve(self.buffer.capacity().max(8192));
        }
    }
}

/// Decode the original bytes retained by a fetch for later extraction.
pub(super) fn decode_retained_body(content_type: &str, bytes: &[u8]) -> String {
    let mut body = CapturedBody::new(content_type, 0, usize::MAX);
    body.decode(bytes, true);
    body.window.output
}

fn file_read_follow_up(path: &str) -> Value {
    json!({
        "tool": "file_read",
        "arguments": {
            "path": path
        }
    })
}

pub(crate) fn parse_fetch_url(url: &str, tool_name: &str) -> Result<reqwest::Url, ToolError> {
    let parsed = reqwest::Url::parse(url).map_err(|error| ToolError::InvalidParameters {
        name: tool_name.to_owned(),
        message: format!("Invalid URL: {error}"),
    })?;

    ensure_fetch_scheme(&parsed, tool_name)?;
    Ok(parsed)
}

fn ensure_fetch_scheme(url: &reqwest::Url, tool_name: &str) -> Result<(), ToolError> {
    match url.scheme() {
        "http" | "https" => Ok(()),
        scheme => Err(ToolError::InvalidParameters {
            name: tool_name.to_owned(),
            message: format!("Unsupported URL scheme: {scheme}"),
        }),
    }
}

/// Refuse an address that leads to this machine or a private network.
pub(crate) async fn ensure_url_target_is_safe(
    parsed_url: &reqwest::Url,
    tool_name: &str,
) -> Result<(), ToolError> {
    check_url_target(parsed_url, tool_name, std::convert::identity).await
}

/// Let a caller explain how to allow a local destination. A failed lookup
/// or an unreadable interface list does not establish that it is local.
pub(crate) async fn check_url_target(
    parsed_url: &reqwest::Url,
    tool_name: &str,
    local: impl Fn(String) -> String,
) -> Result<(), ToolError> {
    match private_destination(parsed_url, tool_name).await? {
        None => Ok(()),
        Some(private) => Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: if private.established {
                local(private.words)
            } else {
                private.words
            },
        }),
    }
}

/// How an address leads to this machine or a private network.
struct PrivateDestination {
    words: String,
    /// Whether it is known to, and not only taken to where Swage cannot tell.
    established: bool,
}

/// How `parsed_url` leads to this machine or a private network; `None` for a
/// public address.
async fn private_destination(
    parsed_url: &reqwest::Url,
    tool_name: &str,
) -> Result<Option<PrivateDestination>, ToolError> {
    let host = parsed_url
        .host()
        .ok_or_else(|| ToolError::InvalidParameters {
            name: tool_name.to_owned(),
            message: "URL must include a host".to_owned(),
        })?;

    let port = parsed_url
        .port_or_known_default()
        .ok_or_else(|| ToolError::InvalidParameters {
            name: tool_name.to_owned(),
            message: "URL must include a recognised port".to_owned(),
        })?;

    // An address literal is checked as written; only a name is looked up.
    let host = match host {
        url::Host::Ipv4(ip) => return Ok(private_address(IpAddr::V4(ip))),
        url::Host::Ipv6(ip) => return Ok(private_address(IpAddr::V6(ip))),
        url::Host::Domain(host) => host,
    };

    if is_blocked_hostname(host) {
        return Ok(Some(PrivateDestination {
            words: format!("Blocked private or metadata destination: {host}"),
            established: true,
        }));
    }

    let resolved = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: format!("Failed to resolve {host}: {error}"),
        })?;

    let mut saw_address = false;
    for addr in resolved {
        saw_address = true;
        if let Some(private) = private_address(addr.ip()) {
            return Ok(Some(private));
        }
    }

    if !saw_address {
        return Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: format!("Failed to resolve {host}: no addresses returned"),
        });
    }

    Ok(None)
}

fn is_blocked_hostname(host: &str) -> bool {
    BLOCKED_HOSTNAMES
        .iter()
        .any(|blocked| host.eq_ignore_ascii_case(blocked))
}

fn private_address(ip: IpAddr) -> Option<PrivateDestination> {
    if swage_provider::endpoint_reach::is_private_or_metadata_address(ip) {
        return Some(PrivateDestination {
            words: format!("Blocked private or metadata destination: {ip}"),
            established: true,
        });
    }
    match swage_provider::own_addresses::leads_here(ip) {
        Ok(false) => None,
        Ok(true) => Some(PrivateDestination {
            words: format!("Blocked destination on this machine: {ip}"),
            established: true,
        }),
        Err(error) => Some(PrivateDestination {
            words: format!(
                "Blocked destination {ip}: Swage could not read the network addresses of the machine it runs on, so it cannot tell whether this is one of them: {error}"
            ),
            established: false,
        }),
    }
}

fn ensure_public_ip(ip: IpAddr, tool_name: &str) -> Result<(), ToolError> {
    match private_address(ip) {
        None => Ok(()),
        Some(private) => Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: private.words,
        }),
    }
}

fn ensure_connected_peer_is_safe(
    remote_addr: Option<SocketAddr>,
    tool_name: &str,
) -> Result<(), ToolError> {
    let Some(remote_addr) = remote_addr else {
        return Err(ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: "Could not verify the connected peer address".to_owned(),
        });
    };

    ensure_public_ip(remote_addr.ip(), tool_name)
}

/// Convert an HTML page to readable plain text: navigation, scripts and style
/// elements are left out.
///
/// A line ends only where the page ends one. The text is searched for stored
/// secrets afterwards, each as a whole, so one broken over two lines would be
/// given to the agent.
pub(crate) fn html_to_text(bytes: &[u8]) -> String {
    page_text(bytes).unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())
}

fn page_text(bytes: &[u8]) -> Result<String, html2text::Error> {
    let config = html2text::config::plain();
    let page = config.parse_html(bytes)?;
    // Kept whole: a node that goes empties every one beneath it.
    let holder = config.parse_html(BETWEEN_CELLS)?.document;
    let mut between_cells = holder.clone();
    while let Some(inner) = between_cells.clone().children.borrow().last() {
        between_cells = inner.clone();
    }
    set_out_as_lines(&page.document, &between_cells);
    let tree = config.dom_to_render_tree(&page)?;
    config.render_to_string(tree, UNBROKEN)
}

/// A width no line of a page reaches.
const UNBROKEN: usize = u32::MAX as usize;

/// What a page is made of. The renderer gives its type no name of its own.
type PageNode = <html2text::Handle as std::ops::Deref>::Target;

/// What sets two cells of a row apart.
const BETWEEN_CELLS: &[u8] = b"<span> | </span>";

/// Make each row of each table in `page` a line, with `between` its cells,
/// and take out the places where a word may be broken. A table laid out in
/// columns pads every cell to the longest of its column, which with lines of
/// any length makes a small page a very large text.
fn set_out_as_lines(page: &html2text::Handle, between: &html2text::Handle) {
    let mut left = vec![page.clone()];
    while let Some(parent) = left.pop() {
        let children = parent.children.take();
        let mut set_out = Vec::with_capacity(children.len());
        let mut cells = 0;
        for child in children {
            let name = match &child.data {
                html2text::Element { name, .. } => name.local.as_ref(),
                _ => "",
            };
            let child = match name {
                "wbr" => continue,
                "table" | "thead" | "tbody" | "tfoot" | "tr" => laid_out_as(&child, true),
                "td" | "th" => {
                    cells += 1;
                    if cells > 1 {
                        set_out.push(between.clone());
                    }
                    laid_out_as(&child, false)
                }
                _ => child,
            };
            left.push(child.clone());
            set_out.push(child);
        }
        parent.children.replace(set_out);
    }
}

/// The element `node` with all that is in it, as a block of its own or as
/// part of the line it is in.
fn laid_out_as(node: &html2text::Handle, block: bool) -> html2text::Handle {
    let mut data = node.data.clone();
    if let html2text::Element { name, .. } = &mut data {
        name.local = if block {
            html2text::local_name!("div")
        } else {
            html2text::local_name!("span")
        };
    }
    let laid_out = PageNode::new(data);
    laid_out.children.replace(node.children.take());
    laid_out
}

/// What a fetch answers for an HTML `body` of which it held `held` bytes.
#[cfg(test)]
pub(super) async fn html_page_cut_at(body: &str, held: usize) -> Value {
    let mut captured = CapturedBody::new("text/html; charset=utf-8", 0, held);
    captured.decode(body.as_bytes(), true);
    let (window, _) = html_window(captured.window, 0, 1000).await.unwrap();
    window
        .result("url_fetch", json!({}), String::new())
        .unwrap()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use swage_tool::context::MockToolContext;

    fn tool() -> UrlFetchTool {
        UrlFetchTool {
            timeout: Duration::from_secs(10),
            max_output_bytes: 1_000_000,
        }
    }

    fn ctx() -> MockToolContext {
        MockToolContext::new("agent-test", "sess-test")
    }

    async fn turn_with_listed_site() -> crate::tool_executor::GatewayToolContext {
        use swage_protocol::client::permission::PermissionPreset;

        let mut config = swage_config::ResolvedConfig::default();
        config
            .waits_for_yes
            .0
            .push("site:93.184.216.34".parse().unwrap());
        let (state, session) =
            crate::test_support::make_state_with_config(Vec::new(), config).await;
        let access =
            crate::turn::TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
        let mut gateway = crate::tool_executor::GatewayToolContext::new(
            &MockToolContext::new("agent", session.to_string()),
            tokio::sync::mpsc::unbounded_channel().0,
            state.storage.clone(),
        )
        .with_app_state(Some(state));
        gateway.access = Some(std::sync::Arc::new(access));
        gateway
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_listed_public_site_needs_one_yes_to_fetch_in_the_turn() {
        use std::sync::{Arc, Mutex};
        use swage_protocol::client::question::{AnswerScope, QuestionSubject};
        use swage_tool::question::{AskQuestion, QuestionError, ToolQuestion};

        #[derive(Default)]
        struct Person(Mutex<Vec<QuestionSubject>>);

        #[async_trait]
        impl AskQuestion for Person {
            async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
                self.0.lock().unwrap().push(question.subject);
                Ok(AnswerScope::Once)
            }
        }

        let person = Arc::new(Person::default());
        let gateway = turn_with_listed_site()
            .await
            .with_questions(Some(person.clone()));
        for url in [
            "http://93.184.216.35/",
            "http://93.184.216.34/",
            "https://93.184.216.34/page",
        ] {
            let target = url.parse().unwrap();
            let params = json!({ "url": url });
            assert_eq!(
                tool().allow(&target, &params, &gateway).await.unwrap(),
                Destination::Public
            );
        }
        assert_eq!(
            *person.0.lock().unwrap(),
            [QuestionSubject::Site {
                host: "93.184.216.34".into()
            }]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_redirect_to_a_listed_public_site_stops_without_a_yes() {
        // Keep even an unexpected second request on the local test server.
        let endpoint = axum::Router::new()
            .route(
                "/start",
                axum::routing::get(|| async {
                    axum::response::Redirect::temporary("http://93.184.216.34/next")
                }),
            )
            .route("/next", axum::routing::get(|| async { "next" }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(&proxy).unwrap())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let gateway = turn_with_listed_site().await;
        let start = format!("{proxy}/start");
        let result = tool()
            .fetch_response(
                &client,
                (start.parse().unwrap(), Destination::Private),
                &json!({"url": start}),
                &gateway,
            )
            .await;
        server.abort();
        let Err(ToolError::ResourceRefused { refusal, .. }) = result else {
            panic!("expected the redirect to wait for the person, got {result:?}");
        };
        assert_eq!(refusal.lacks[0].name, "site:93.184.216.34");
        assert_eq!(
            refusal.lacks[0].because,
            Some(swage_protocol::client::resource::RefusedBecause::NobodyToAsk)
        );
    }

    #[test]
    fn classifies_media_types_independently_of_case_and_parameters() {
        assert_eq!(text_content_type("Text/HTML; charset=UTF-8"), Some(true));
        assert_eq!(text_content_type("text/plain"), Some(false));
        assert_eq!(
            text_content_type("Application/JSON; charset=utf-8"),
            Some(false)
        );
        assert_eq!(
            text_content_type("application/octet-stream; profile=\"text/plain\""),
            None
        );
        assert_eq!(
            text_content_type("application/json-patch+json"),
            Some(false)
        );
    }

    #[test]
    fn resolves_relative_redirects_and_names_refused_destinations() {
        use axum::http::Response;
        use reqwest::ResponseBuilderExt;

        let redirect = |location| {
            Response::builder()
                .status(302)
                .url("http://example.com/old/page".parse().unwrap())
                .header("location", location)
                .body("")
                .unwrap()
                .into()
        };
        let target = redirect_target(&redirect("../new/page"), "url_fetch")
            .unwrap()
            .unwrap();
        assert_eq!(target.as_str(), "http://example.com/new/page");

        let error = redirect_target(&redirect("file:///index.html"), "url_fetch").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("file:///index.html"), "{message}");
        assert_eq!(message.matches("url_fetch").count(), 1, "{message}");
    }

    #[tokio::test]
    async fn the_fetch_client_hands_a_redirect_back_unfollowed() {
        let endpoint = axum::Router::new()
            .route(
                "/moved",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [(axum::http::header::LOCATION, "/landed")],
                    )
                }),
            )
            .route("/landed", axum::routing::get(|| async { "landed" }));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = reqwest::Url::parse(&format!("http://{}/moved", listener.local_addr().unwrap()))
            .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let response = fetch_client(&url).unwrap().get(url).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert_eq!(response.headers()[reqwest::header::LOCATION], "/landed");
        server.abort();
    }

    #[tokio::test]
    async fn a_private_address_is_refused_outside_a_turn_naming_the_tool_once() {
        let target = "http://127.0.0.1/".parse().unwrap();
        let error = tool().allow(&target, &json!({}), &ctx()).await.unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("Blocked private or metadata destination"),
            "{message}"
        );
        assert_eq!(message.matches("url_fetch").count(), 1, "{message}");
    }

    #[tokio::test]
    async fn ipv6_literals_are_judged_by_the_address_they_reach() {
        let public = "http://[2606:4700:4700::1111]/".parse().unwrap();
        ensure_url_target_is_safe(&public, "url_fetch")
            .await
            .expect("a public IPv6 literal is fetched");

        for mapped in [
            "http://[::ffff:127.0.0.1]:8080/",
            "http://[::ffff:10.0.0.1]/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
        ] {
            let target: reqwest::Url = mapped.parse().unwrap();
            let error = ensure_url_target_is_safe(&target, "url_fetch")
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Blocked private or metadata destination"),
                "{mapped}: {error}"
            );
        }

        let mapped_loopback = SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), 80));
        assert!(ensure_connected_peer_is_safe(Some(mapped_loopback), "url_fetch").is_err());
    }

    #[tokio::test]
    async fn returns_error_for_missing_url() {
        let err = tool().execute(json!({}), &ctx()).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidParameters { .. }));
        assert!(err.to_string().contains("url"), "got: {err}");
    }

    #[tokio::test]
    async fn rejects_private_ipv4_targets() {
        let err = tool()
            .execute(json!({ "url": "http://127.0.0.1/test" }), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ExecutionFailed { .. }));
        assert!(
            err.to_string()
                .contains("Blocked private or metadata destination")
        );
    }

    #[tokio::test]
    async fn rejects_metadata_hostname_targets() {
        let err = tool()
            .execute(
                json!({ "url": "http://metadata.google.internal/computeMetadata/v1" }),
                &ctx(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ExecutionFailed { .. }));
        assert!(
            err.to_string()
                .contains("Blocked private or metadata destination")
        );
    }

    #[tokio::test]
    async fn tool_metadata() {
        let t = tool();
        assert_eq!(t.name(), "url_fetch");
        assert!(t.description().contains("HTML"));
        let params = t.parameters();
        assert!(params["properties"]["url"].is_object());
        assert!(params["properties"]["offset_bytes"].is_object());
        assert_eq!(params["required"][0].as_str(), Some("url"));
    }

    #[tokio::test]
    async fn times_out_on_unreachable_host() {
        let t = UrlFetchTool {
            // Use a very short timeout so the test doesn't hang.
            timeout: Duration::from_millis(50),
            max_output_bytes: 1_000_000,
        };
        // RFC 5737 TEST-NET — guaranteed not routable, connection will time out.
        let err = t
            .execute(json!({ "url": "http://192.0.2.1/test" }), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ExecutionFailed { .. }));
        // Should mention a timeout or connection failure, not panic.
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn html_to_text_strips_tags() {
        let html = b"<html><body><h1>Hello</h1><p>World</p></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Hello"), "got: {text}");
        assert!(text.contains("World"), "got: {text}");
        assert!(!text.contains("<h1>"), "tags should be stripped: {text}");
    }

    /// What is searched for a stored value is this text, a value at a time.
    #[test]
    fn a_long_value_in_a_page_is_whole_in_its_text_wherever_it_stands() {
        let token = "t0k3n".repeat(60);
        let phrase = "correct horse battery staple";
        for lead in [0, 90, 100, 110] {
            let lead = "a ".repeat(lead / 2);
            for (kind, page) in [
                ("paragraph", format!("<p>{lead}{phrase} {token} end</p>")),
                ("list", format!("<ul><li>{lead}{phrase}<li>{token}</ul>")),
                (
                    "table",
                    format!(
                        "<table><tr><th>{lead}<th>Value<tr><td>key<td>{phrase}\
                         <tr><td>token<td><p>{token}</p></table>"
                    ),
                ),
                ("code", format!("<pre>{lead}{phrase}\n{token}</pre>")),
                (
                    "quote",
                    format!("<blockquote>{lead}{phrase} {token}</blockquote>"),
                ),
                (
                    "link",
                    format!("<a href='https://example.org/?t={token}'>{lead}{phrase}</a>"),
                ),
                (
                    "breaks",
                    format!("<p>{lead}{phrase} {}</p>", token.replace('n', "n<wbr>")),
                ),
            ] {
                let text = html_to_text(page.as_bytes());
                assert!(text.contains(&token), "{kind}: {text}");
                assert!(text.contains(phrase), "{kind}: {text}");
            }
        }
    }

    #[test]
    fn a_table_reads_a_row_to_a_line_and_one_long_cell_pads_no_other() {
        let page = "<table><caption>Ports</caption><tr><th>Name</th><th>Port</th></tr>\
            <tr><td>web</td><td>80</td></tr></table><p>after</p>";
        assert_eq!(
            html_to_text(page.as_bytes())
                .lines()
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>(),
            ["Ports", "Name | Port", "web | 80", "after"]
        );

        let rows = "<tr><td>a</td><td>b</td></tr>".repeat(2000);
        let long = "word ".repeat(5000);
        let page = format!("<table>{rows}<tr><td>{long}</td><td>c</td></tr></table>");
        assert!(html_to_text(page.as_bytes()).len() < page.len());
    }

    #[test]
    fn html_to_text_handles_empty() {
        let text = html_to_text(b"");
        // Should not panic — empty or whitespace output is fine.
        let _ = text;
    }

    #[test]
    fn connected_peer_validation_rejects_private_address() {
        let err = ensure_connected_peer_is_safe(
            Some(SocketAddr::from(([127, 0, 0, 1], 80))),
            "url_fetch",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Blocked private or metadata destination")
        );
    }

    #[test]
    fn connected_peer_validation_rejects_missing_remote_address() {
        let err = ensure_connected_peer_is_safe(None, "url_fetch").unwrap_err();
        assert!(
            err.to_string()
                .contains("Could not verify the connected peer address")
        );
    }

    #[test]
    fn late_page_skips_the_decoded_prefix_and_rejects_a_split_offset() {
        let mut body = CapturedBody::new("text/plain", 100_000, 1);
        body.decode(&vec![b'a'; 100_000], false);
        assert!(body.window.output.is_empty());
        body.decode("😀z".as_bytes(), true);
        assert_eq!(body.window.output, "😀");
        assert_eq!(body.window.total_bytes, 100_005);
        let mut split = OutputWindow::new(2, 4);
        split.push("😀");
        assert!(split.result("url_fetch", json!({}), String::new()).is_err());
    }

    fn read_html(content_type: &str, chunks: &[&[u8]]) -> String {
        let mut body = CapturedBody::new(content_type, 0, 4096);
        for chunk in chunks {
            body.decode(chunk, false);
        }
        body.decode(&[], true);
        html_to_text(body.window.output.as_bytes())
            .trim()
            .to_owned()
    }

    #[test]
    fn html_meta_decodes_legacy_bytes_with_no_header_charset() {
        for declaration in [
            r#"<meta charset="iso-8859-1">"#,
            r#"<META CONTENT='text/html; charset="Windows-1252"' HTTP-EQUIV=Content-Type>"#,
        ] {
            let page = [
                b"<html><head>".as_slice(),
                declaration.as_bytes(),
                b"</head><body>caf\xe9 \x80</body></html>",
            ]
            .concat();
            for split in [0, b"<html><head><meta char".len()] {
                assert_eq!(
                    read_html("text/html", &[&page[..split], &page[split..]]),
                    "café €",
                    "{declaration}, split at {split}"
                );
            }
        }
    }

    #[test]
    fn html_charset_probe_replays_the_prefix_and_the_rest_of_the_same_chunk() {
        let prefix = b"<meta charset=windows-1252><p>";
        let padding = vec![b' '; HTML_CHARSET_PREFIX_BYTES];
        assert_eq!(
            read_html("text/html", &[prefix, &padding, b"caf\xe9</p>"]),
            "café"
        );
        let tail = [padding.as_slice(), b"caf\xe9</p>"].concat();
        assert_eq!(read_html("text/html", &[prefix, &tail]), "café");
    }

    #[test]
    fn html_charset_uses_bom_then_http_then_meta_then_utf8() {
        let page = "<meta charset=windows-1252><p>café</p>";
        assert_eq!(
            read_html("text/html; charset=utf-8", &[page.as_bytes()]),
            "café"
        );
        assert_eq!(
            read_html(
                "text/html; charset=windows-1252",
                &[b"\xef", b"\xbb\xbf", page.as_bytes()]
            ),
            "café"
        );
        assert_eq!(
            read_html(
                "text/html; charset=unknown",
                &[b"<meta charset=windows-1252><p>caf\xe9</p>"]
            ),
            "café"
        );
        assert_eq!(
            read_html("text/html", &["<!-- <meta charset=windows-1252> --><script>\"<meta charset=windows-1252>\"</script><meta content='text/html; charset=windows-1252'><p>café</p>".as_bytes()]),
            "café"
        );
        let mut text = CapturedBody::new("text/plain", 0, 4096);
        text.decode(b"<meta charset=windows-1252>caf\xe9", true);
        assert_eq!(text.window.output, "<meta charset=windows-1252>caf�");
    }

    #[test]
    fn utf8_decoding_keeps_a_character_split_across_chunks() {
        let emoji = "😀".as_bytes();
        for split in 1..emoji.len() {
            let mut body = CapturedBody::new("text/plain", 0, 5);
            body.decode(b"a", false);
            body.decode(&emoji[..split], false);
            body.decode(&emoji[split..], false);
            body.decode(b"b", true);
            assert_eq!(body.window.output, "a😀");
            assert_eq!(body.window.total_bytes, 6);
        }
    }

    /// The tool, let through to the test's own server on this machine.
    struct LocalFetch(UrlFetchTool);

    #[async_trait]
    impl Tool for LocalFetch {
        fn name(&self) -> &str {
            self.0.name()
        }
        fn description(&self) -> &str {
            self.0.description()
        }
        fn parameters(&self) -> Value {
            self.0.parameters()
        }
        fn continuation_fields(&self) -> &[&str] {
            self.0.continuation_fields()
        }
        fn asked_again(&self, field: &str, params: &Value, next: &Value) -> Option<Value> {
            self.0.asked_again(field, params, next)
        }
        fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
            self.0.fixed_effect()
        }
        fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
            self.0.validate_call(params)
        }
        async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            let url: reqwest::Url = params["url"].as_str().unwrap().parse().unwrap();
            let call = UrlFetchTool {
                timeout: self.0.timeout,
                max_output_bytes: call_limits::page_size(
                    &params,
                    self.name(),
                    self.0.max_output_bytes,
                )?,
            };
            let selection = ReadSelection::for_call(self.name(), &params, ctx)?;
            call.fetch_and_retain(
                fetch_client(&url).unwrap(),
                (url, Destination::Private),
                selection,
                &params,
                ctx,
            )
            .await
        }
    }

    /// An address, and an agent that holds the web's tools, with `file_read`
    /// or without.
    struct Site {
        url: String,
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        server: tokio::task::JoinHandle<()>,
        home: tempfile::TempDir,
    }

    impl Drop for Site {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl Site {
        /// Serves `body` to the first request. Every later one gets
        /// `changed`, as a page that is not the same twice.
        async fn serving(media_type: &str, body: Vec<u8>, changed: Vec<u8>) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};

            let requests = std::sync::Arc::new(AtomicUsize::new(0));
            let (seen, media_type) = (requests.clone(), media_type.to_owned());
            let app = axum::Router::new().route(
                "/{name}",
                axum::routing::get(move || {
                    let first = seen.fetch_add(1, Ordering::SeqCst) == 0;
                    let body = if first { body.clone() } else { changed.clone() };
                    let header = [(axum::http::header::CONTENT_TYPE, media_type.clone())];
                    async move { (header, body) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/answer", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                url,
                requests,
                server,
                home: tempfile::tempdir().unwrap(),
            }
        }

        fn requests(&self) -> usize {
            self.requests.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn call(
            &self,
            with_file_read: bool,
            name: &str,
            arguments: Value,
        ) -> Result<Value, ToolError> {
            let mut tools: Vec<std::sync::Arc<dyn Tool>> =
                vec![std::sync::Arc::new(LocalFetch(tool()))];
            if with_file_read {
                tools.push(std::sync::Arc::new(crate::tool::file_read::FileReadTool {
                    max_output_bytes: 1_000_000,
                }));
            }
            let mut ctx = ctx();
            ctx.working_directory = self.home.path().to_owned();
            crate::tool::ToolDispatcher::allow_all(tools)
                .dispatch(name, arguments, &ctx, "agent-test")
                .await
                .map(|output| output.result)
        }

        /// The text of the whole answer, by the calls each result names, and
        /// the tools that gave it.
        async fn read_through(&self, with_file_read: bool, size: usize) -> (String, Vec<String>) {
            let mut call = json!({"tool": "url_fetch", "arguments": {"url": self.url, "max_output_bytes": size}});
            let (mut text, mut tools) = (String::new(), Vec::new());
            loop {
                let name = call["tool"].as_str().unwrap().to_owned();
                let result = self
                    .call(with_file_read, &name, call["arguments"].clone())
                    .await
                    .unwrap();
                tools.push(name);
                text.push_str(result["output"].as_str().unwrap());
                match result.get("follow_up") {
                    Some(next) => call = next.clone(),
                    None => return (text, tools),
                }
            }
        }
    }

    const PAGE: &str = "<html><body><h1>Ferry</h1><p>Café crossings, 😀 daily.</p>\
        <ul><li>07:15<li>23:40</ul><p>The last one is late.</p></body></html>";

    /// However the text was sent, and wherever the parts fall, an agent that
    /// can open files reads the rest of the answer it was given, though the
    /// address now answers with something else.
    #[tokio::test]
    async fn the_rest_of_a_page_is_the_rest_of_the_same_answer() {
        let words = "Café crossings, 😀 daily. ".repeat(4);
        let latin = b"caf\xe9 cr\xe8me \x80 ".repeat(6);
        let broken = [b"one \xff two ".repeat(6), words.clone().into_bytes()].concat();
        let marked = ["\u{feff}", &words].concat();
        for (media_type, body, expected) in [
            ("text/html", PAGE.into(), html_to_text(PAGE.as_bytes())),
            ("text/plain", words.clone().into_bytes(), words.clone()),
            (
                "text/plain; charset=windows-1252",
                latin,
                "café crème € ".repeat(6),
            ),
            (
                "text/plain",
                broken,
                ["one \u{fffd} two ".repeat(6), words.clone()].concat(),
            ),
            ("text/plain", marked.into_bytes(), words.clone()),
        ] {
            for size in [1, 7, 40] {
                let site = Site::serving(media_type, body.clone(), b"changed".into()).await;
                let (text, tools) = site.read_through(true, size).await;
                assert_eq!(text, expected, "{media_type} in parts of {size}");
                assert_eq!(site.requests(), 1);
                assert!(tools[1..].iter().all(|tool| tool == "file_read"));
            }
        }
    }

    /// With the web's tools alone, the request is made again, and every kind
    /// of answer is still read to its end.
    #[tokio::test]
    async fn an_agent_that_opens_no_files_reads_on_by_fetching_again() {
        use crate::tool::pdf::tests::{lines, pdf};

        let pages = [lines(&["Alpha first", "Alpha second"]), lines(&["Beta"])];
        let report = pdf(&pages.each_ref().map(String::as_str));
        for (media_type, body) in [
            ("text/html", PAGE.as_bytes().to_vec()),
            ("text/plain", "Café crossings".into()),
            ("application/pdf", report),
        ] {
            let site = Site::serving(media_type, body.clone(), body).await;
            let (whole, _) = site.read_through(false, 1_000_000).await;
            assert!(whole.contains("Beta") || whole.contains("Café"), "{whole}");
            for size in [5, 11] {
                let (text, tools) = site.read_through(false, size).await;
                assert_eq!(text, whole, "{media_type} in parts of {size}");
                assert!(tools.len() > 1 && tools.iter().all(|tool| tool == "url_fetch"));
            }
        }
    }

    /// `file_read` takes a file with a NUL in it for no text, so it is not
    /// what such an answer is read on with.
    #[tokio::test]
    async fn a_text_that_file_read_refuses_is_still_read_to_its_end() {
        for media_type in ["text/plain", "text/plain; charset=windows-1252"] {
            let body = b"one\0two three four".to_vec();
            let site = Site::serving(media_type, body.clone(), body).await;
            let (text, _) = site.read_through(true, 6).await;
            assert_eq!(text, "one\0two three four");
        }
    }

    /// A PDF and a picture at an address read as the same bytes in a file do,
    /// also where the server only says that it is some file.
    #[tokio::test]
    async fn a_pdf_or_a_picture_at_an_address_reads_as_it_does_in_a_file() {
        use crate::tool::pdf::tests::{BLUE_SQUARE, lines, pdf};

        let mut picture = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_fn(200, 100, |x, _| image::Rgb([x as u8, 0, 0]))
            .write_to(&mut picture, image::ImageFormat::Png)
            .unwrap();
        let alpha = lines(&["Alpha"]);
        let part = json!({"left": 50, "top": 0, "right": 100, "bottom": 50});
        for (declared, body, media_type, asked) in [
            (
                "application/pdf",
                pdf(&[&alpha, &alpha]),
                PDF_MEDIA_TYPE,
                json!({}),
            ),
            (
                "application/octet-stream",
                pdf(&[&alpha, BLUE_SQUARE]),
                PDF_MEDIA_TYPE,
                json!({"page": 2}),
            ),
            (
                "application/pdf",
                pdf(&[&alpha, &alpha]),
                PDF_MEDIA_TYPE,
                json!({"as_pictures": true}),
            ),
            (
                "image/png",
                picture.get_ref().clone(),
                "image/png",
                json!({}),
            ),
            (
                "binary/octet-stream",
                picture.get_ref().clone(),
                "image/png",
                json!({"part": part}),
            ),
        ] {
            let site = Site::serving(declared, body.clone(), b"changed".into()).await;
            let mut arguments = asked.clone();
            arguments["url"] = json!(site.url);
            let fetched = site.call(true, "url_fetch", arguments).await.unwrap();
            assert_eq!(fetched["media_type"], media_type);
            let path = fetched["raw_body_artifact_path"].clone();
            assert_eq!(
                std::fs::read(site.home.path().join(path.as_str().unwrap())).unwrap(),
                body
            );

            let mut arguments = asked.clone();
            arguments["path"] = path;
            let read = site.call(true, "file_read", arguments).await.unwrap();
            for field in ["images", "total_pages", "follow_up"] {
                assert_eq!(fetched.get(field), read.get(field), "{field} of {asked}");
            }
            if read.get("images").is_none() {
                assert_eq!(fetched["output"], read["output"]);
            } else {
                assert_eq!(fetched["images"].as_array().unwrap().len(), 1);
            }
        }
    }

    #[tokio::test]
    async fn what_cannot_be_read_is_refused_and_leaves_no_file() {
        let archive = [b"PK\x03\x04".as_slice(), &[0; 5000]].concat();
        for (media_type, body, asked) in [
            ("application/zip", archive.clone(), json!({})),
            ("application/octet-stream", archive, json!({})),
            (
                "application/pdf",
                b"%PDF-1.7\nnothing more".to_vec(),
                json!({}),
            ),
            ("text/html", PAGE.into(), json!({"page": 2})),
        ] {
            let site = Site::serving(media_type, body, Vec::new()).await;
            let mut arguments = asked;
            arguments["url"] = json!(site.url);
            let error = site.call(true, "url_fetch", arguments).await.unwrap_err();
            assert!(error.to_string().contains("url_fetch"), "{error}");
            let left = walkdir(site.home.path());
            assert!(left.is_empty(), "{left:?}");
        }
    }

    /// The files under `path`, without the one that keeps them out of git.
    fn walkdir(path: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(path)
            .unwrap()
            .flat_map(|entry| {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walkdir(&path)
                } else {
                    vec![path]
                }
            })
            .filter(|path| !path.ends_with(".gitignore"))
            .collect()
    }

    /// An answer that fits is only itself and the body it came from.
    #[tokio::test]
    async fn a_short_answer_has_no_next_call_and_no_second_file() {
        for (media_type, body) in [("text/html", "<p>abc</p>"), ("text/plain", "abc")] {
            let site = Site::serving(media_type, body.into(), Vec::new()).await;
            let result = site
                .call(true, "url_fetch", json!({"url": site.url}))
                .await
                .unwrap();
            assert_eq!(result["output"].as_str().unwrap().trim(), "abc");
            for field in ["follow_up", "truncated", TEXT_ARTIFACT_FIELD, "capture"] {
                assert!(result.get(field).is_none(), "{field}: {result}");
            }
            let raw = site
                .home
                .path()
                .join(result["raw_body_artifact_path"].as_str().unwrap());
            assert_eq!(walkdir(site.home.path()), [raw]);
        }
    }
}
