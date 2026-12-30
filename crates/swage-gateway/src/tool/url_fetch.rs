//! URL fetch tool — fetches web surface content and extracts readable text.
//!
//! HTML responses are converted to plain text. JSON and plain text are
//! returned as-is. Binary content types are rejected. Output is truncated
//! to the configured byte limit.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use super::call_limits;
use super::cut_edges::{TextCut, note_cut};
use super::output_window::{OutputWindow, optional_offset_bytes};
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
    create_pending_tool_output_artifact, tool_output_artifact_path, truncated_output_value,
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
const RAW_HTML_ARTIFACT_FILENAME: &str = "raw-body.html";
const RAW_TEXT_ARTIFACT_FILENAME: &str = "raw-body.txt";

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

    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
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
                }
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
        optional_offset_bytes(params, self.name())?;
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
        let offset_bytes = optional_offset_bytes(&params, self.name())?;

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
        let mut value = call
            .fetch_and_retain(client, (parsed_url, first), url, offset_bytes, &params, ctx)
            .await
            .map_err(ToolError::after_execution)?;
        if let Some(follow) = value.get_mut("follow_up") {
            for key in ["timeout_secs", "max_output_bytes"] {
                if let Some(setting) = params.get(key) {
                    follow["arguments"][key] = setting.clone();
                }
            }
        }
        Ok(value)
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
        url: String,
        offset_bytes: usize,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        let mut response = self.fetch_response(&client, first, params, ctx).await?;
        let final_url = response.url().to_string();
        let status = response.status();
        if !status.is_success() {
            return Err(self.fetch_error(format!("HTTP {status}: {final_url}")));
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream");
        let Some(is_html) = text_content_type(content_type) else {
            return Err(self.fetch_error(format!("Unsupported content type: {content_type}")));
        };
        let content_type = content_type.to_owned();
        if offset_bytes > 0 && is_html {
            return Err(ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: "offset_bytes is only supported for text and JSON responses".to_owned(),
            });
        }

        let mut body = CapturedBody::new(&content_type, offset_bytes, self.max_output_bytes);
        // Every body is retained as fetched, whatever its size: the file is
        // what a later knowledge_record captures, so the knowledge base holds
        // the bytes the platform fetched and never the model's retelling.
        let raw_body_artifact_path = tool_output_artifact_path(
            ctx,
            if is_html {
                RAW_HTML_ARTIFACT_FILENAME
            } else {
                RAW_TEXT_ARTIFACT_FILENAME
            },
        );
        let (mut writer, pending) =
            create_pending_tool_output_artifact(ctx, &raw_body_artifact_path.absolute)
                .await
                .map_err(|error| {
                    self.fetch_error(format!("Failed to create raw body artifact: {error}"))
                })?;
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|e| ToolError::ExecutionFailed {
                    name: self.name().to_owned(),
                    message: format!("Failed to read response body at {final_url}: {e}"),
                })?;
            let Some(chunk) = chunk else { break };
            writer.write_all(&chunk).await.map_err(|error| {
                self.fetch_error(format!("Failed to write raw body artifact: {error}"))
            })?;
            body.decode(&chunk, false);
        }
        writer.flush().await.map_err(|error| {
            self.fetch_error(format!("Failed to write raw body artifact: {error}"))
        })?;
        drop(writer);

        body.decode(&[], true);

        let retained = RetainedBody {
            artifact_path: &raw_body_artifact_path.reported,
            media_type: &content_type,
            capture: capture_hint(ctx),
        };
        let mut value = if is_html {
            fetch_html_output_value(
                &html_to_text(body.window.output.as_bytes()),
                self.max_output_bytes,
                body.window.total_bytes,
                body.window.output.len(),
                &retained,
            )
        } else {
            fetch_text_output_value(body.window, &url, &retained)?
        };
        value["final_url"] = json!(final_url);
        pending.commit();
        Ok(value)
    }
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

fn fetch_html_output_value(
    text: &str,
    max_output_bytes: usize,
    total_body_bytes: usize,
    stored_body_bytes: usize,
    retained: &RetainedBody<'_>,
) -> Value {
    let body_cut = total_body_bytes > stored_body_bytes;
    // The line end that closes the page's text would stand between a stored
    // value the body was cut inside and the end.
    let text = if body_cut { text.trim_end() } else { text };
    let mut value = truncated_output_value(text, max_output_bytes);
    describe_retained_body(&mut value, retained);
    if body_cut {
        note_cut(
            &mut value,
            TextCut::Leading {
                replacement_widths: Vec::new(),
            },
        );
        value["truncated"] = json!(true);
        value["total_bytes"] = json!(total_body_bytes);
        value["raw_body_follow_up"] = file_read_follow_up(retained.artifact_path);
    }
    value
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
        }
    }

    fn decode(&mut self, bytes: &[u8], last: bool) {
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
            self.buffer.clear();
            let (result, read, _) = decoder.decode_to_string(bytes, &mut self.buffer, last);
            self.window.push(&self.buffer);
            if result == CoderResult::InputEmpty {
                break;
            }
            bytes = &bytes[read..];
        }
    }
}

/// Decode the original bytes retained by a fetch for later extraction.
pub(super) fn decode_retained_body(content_type: &str, bytes: &[u8]) -> String {
    let mut body = CapturedBody::new(content_type, 0, usize::MAX);
    body.decode(bytes, true);
    body.window.output
}

fn fetch_text_output_value(
    window: OutputWindow,
    url: &str,
    retained: &RetainedBody<'_>,
) -> Result<Value, ToolError> {
    let mut value = window.result("url_fetch", json!({"url":url}), String::new())?;
    describe_retained_body(&mut value, retained);
    Ok(value)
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
pub(super) fn html_page_cut_at(body: &str, held: usize) -> Value {
    let mut captured = CapturedBody::new("text/html; charset=utf-8", 0, held);
    captured.decode(body.as_bytes(), true);
    fetch_html_output_value(
        &html_to_text(captured.window.output.as_bytes()),
        held,
        captured.window.total_bytes,
        captured.window.output.len(),
        &RetainedBody {
            artifact_path: "raw-body.html",
            media_type: "text/html",
            capture: None,
        },
    )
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

    #[tokio::test]
    async fn truncates_large_response() {
        let capped_text = "a".repeat(100);
        let value = fetch_html_output_value(
            &capped_text,
            100,
            200,
            100,
            &retained(".swage/tool-output/turn/call/raw-body.html", "text/html"),
        );

        assert_eq!(value["output"].as_str().unwrap().len(), 100);
        assert_eq!(value["truncated"], json!(true));
        assert_eq!(value["total_bytes"], json!(200));
    }

    fn page(text: &str, offset: usize, limit: usize) -> OutputWindow {
        let mut window = OutputWindow::new(offset, limit);
        window.push(text);
        window
    }

    #[test]
    fn late_page_skips_the_decoded_prefix_and_rejects_a_split_offset() {
        let mut body = CapturedBody::new("text/plain", 100_000, 1);
        body.decode(&vec![b'a'; 100_000], false);
        assert!(body.window.output.is_empty());
        body.decode("😀z".as_bytes(), true);
        assert_eq!(body.window.output, "😀");
        assert_eq!(body.window.total_bytes, 100_005);
        assert!(
            fetch_text_output_value(
                page("😀", 2, 4),
                "https://example.com",
                &retained("file", "text/plain")
            )
            .is_err()
        );
    }

    fn retained(path: &'static str, media_type: &'static str) -> RetainedBody<'static> {
        RetainedBody {
            artifact_path: path,
            media_type,
            capture: Some(json!({
                "tool": "knowledge_record",
                "arguments": { "fetch_call": "tool_call:turn:call:result" },
            })),
        }
    }

    #[test]
    fn html_fetch_output_returns_raw_body_follow_up() {
        let value = fetch_html_output_value(
            "Rendered text",
            100,
            200,
            100,
            &retained(".swage/tool-output/turn/call/raw-body.html", "text/html"),
        );

        assert_eq!(
            value["raw_body_artifact_path"],
            json!(".swage/tool-output/turn/call/raw-body.html")
        );
        assert_eq!(value["raw_body_follow_up"]["tool"], json!("file_read"));
        assert_eq!(
            value["raw_body_follow_up"]["arguments"]["path"],
            json!(".swage/tool-output/turn/call/raw-body.html")
        );
    }

    #[test]
    fn every_fetch_names_its_retained_body_and_the_call_that_captures_it() {
        let value = fetch_html_output_value(
            "Rendered text",
            100,
            13,
            13,
            &retained(".swage/tool-output/turn/call/raw-body.html", "text/html"),
        );
        assert_eq!(
            value["raw_body_artifact_path"],
            json!(".swage/tool-output/turn/call/raw-body.html")
        );
        assert_eq!(value["media_type"], json!("text/html"));
        assert_eq!(value["capture"]["tool"], json!("knowledge_record"));
        assert_eq!(
            value["capture"]["arguments"]["fetch_call"],
            json!("tool_call:turn:call:result")
        );
        assert!(
            value.get("raw_body_follow_up").is_none(),
            "a body that fit needs no follow-up read; it is still retained"
        );

        let text = fetch_text_output_value(
            page("abc", 0, 100),
            "https://example.com/data.txt",
            &retained(".swage/tool-output/turn/call/raw-body.txt", "text/plain"),
        )
        .expect("small text output");
        assert_eq!(text["output"], json!("abc"));
        assert_eq!(
            text["raw_body_artifact_path"],
            json!(".swage/tool-output/turn/call/raw-body.txt")
        );
        assert_eq!(
            text["capture"]["arguments"]["fetch_call"],
            json!("tool_call:turn:call:result")
        );
    }

    /// Decode the full response while retaining just this page.
    fn fetch_body_from(body: &str, max_output_bytes: usize, offset: usize) -> Value {
        let mut captured = CapturedBody::new("text/plain", offset, max_output_bytes);
        captured.decode(body.as_bytes(), true);
        fetch_text_output_value(
            captured.window,
            "https://example.com",
            &retained(".swage/tool-output/turn/call/raw-body.txt", "text/plain"),
        )
        .expect("continuable text output")
    }

    #[test]
    fn a_declared_legacy_charset_uses_decoded_continuation_offsets() {
        for charset in ["ISO-8859-1", "windows-1252"] {
            let mut offset = 0;
            let mut read = String::new();
            loop {
                let mut body =
                    CapturedBody::new(&format!("text/plain; Charset=\"{charset}\""), offset, 3);
                for chunk in [b"caf\xe9 ".as_slice(), b"d\xe9j\xe0 \x80"] {
                    body.decode(chunk, false);
                }
                body.decode(&[], true);
                let value = fetch_text_output_value(
                    body.window,
                    "https://example.com",
                    &retained("raw-body.txt", "text/plain"),
                )
                .unwrap();
                read.push_str(value["output"].as_str().unwrap());
                let Some(next) = value["next_offset_bytes"].as_u64() else {
                    break;
                };
                offset = next as usize;
                assert_eq!(offset, read.len());
                assert_eq!(value["total_bytes"], json!("café déjà €".len()));
            }
            assert_eq!(read, "café déjà €");
        }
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

    /// A text body whose capture limit falls inside a character is read to
    /// its end by following each continuation, with every character whole.
    #[test]
    fn continuations_through_multibyte_text_return_every_character_whole() {
        let body = "a😀b€c😀ü😀 end";
        for max_output_bytes in 1..=9 {
            let mut offset = 0;
            let mut read = String::new();
            loop {
                let value = fetch_body_from(body, max_output_bytes, offset);
                read.push_str(value["output"].as_str().unwrap());
                let Some(next) = value["next_offset_bytes"].as_u64() else {
                    break;
                };
                assert!(body.is_char_boundary(next as usize));
                assert!(next as usize > offset, "each continuation moves on");
                offset = next as usize;
            }
            assert_eq!(read, body, "limit {max_output_bytes}");
        }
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

    #[test]
    fn text_fetch_output_returns_follow_up_offset() {
        let value = fetch_text_output_value(
            page("abcdefghij", 0, 4),
            "https://example.com/data.txt",
            &retained(".swage/tool-output/turn/call/raw-body.txt", "text/plain"),
        )
        .expect("continuable text output");

        assert_eq!(value["output"], json!("abcd"));
        assert_eq!(value["truncated"], json!(true));
        assert_eq!(value["total_bytes"], json!(10));
        assert_eq!(value["offset_bytes"], json!(0));
        assert_eq!(value["next_offset_bytes"], json!(4));
        assert_eq!(value["follow_up"]["tool"], json!("url_fetch"));
        assert_eq!(
            value["follow_up"]["arguments"]["url"],
            json!("https://example.com/data.txt")
        );
        assert_eq!(value["follow_up"]["arguments"]["offset_bytes"], json!(4));
    }

    #[test]
    fn offset_text_fetch_output_continues_from_prior_truncation() {
        let value = fetch_text_output_value(
            page("abcdefghij", 4, 4),
            "https://example.com/data.txt",
            &retained(".swage/tool-output/turn/call/raw-body.txt", "text/plain"),
        )
        .expect("continuable text output");

        assert_eq!(value["output"], json!("efgh"));
        assert_eq!(value["truncated"], json!(true));
        assert_eq!(value["total_bytes"], json!(10));
        assert_eq!(value["offset_bytes"], json!(4));
        assert_eq!(value["next_offset_bytes"], json!(8));
    }

    #[test]
    fn small_text_fetch_output_keeps_simple_shape() {
        let value = fetch_text_output_value(
            page("abc", 0, 100),
            "https://example.com/data.txt",
            &RetainedBody {
                artifact_path: ".swage/tool-output/adhoc/call/raw-body.txt",
                media_type: "text/plain",
                capture: None,
            },
        )
        .expect("small text output");

        assert_eq!(
            value,
            json!({
                "output": "abc",
                "raw_body_artifact_path": ".swage/tool-output/adhoc/call/raw-body.txt",
                "media_type": "text/plain",
            }),
            "outside a recorded turn there is no call to reference, so no capture hint"
        );
    }
}
