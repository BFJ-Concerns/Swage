use std::sync::Arc;

use swage_core::{ChatMessage, CompletionRequest, Role};

use crate::{LlmProvider, ProviderConfig};

/// The unadorned completion request used by provider projection tests.
pub(crate) fn empty_completion_request() -> CompletionRequest {
    CompletionRequest {
        effort: None,
        messages: vec![],
        model: None,
        max_tokens: None,
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    }
}

/// The reasoning a step supplies in the supplied-reasoning tests.
pub(crate) const SUPPLIED: &str = "It has three lines, so it is short.";

/// A question, an answer the step supplied reasoning for, and a follow-up.
pub(crate) fn supplied_reasoning_request() -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            ChatMessage::new(Role::User, "Is the file short?"),
            ChatMessage::new(Role::Assistant, "Yes.")
                .with_supplied_reasoning(Some(SUPPLIED.into())),
            ChatMessage::new(Role::User, "Why?"),
        ],
        ..empty_completion_request()
    }
}

/// The body of the request the turn inspector shows for
/// [`supplied_reasoning_request`], from a provider `make` builds with
/// supplied reasoning `accepted` or not.
pub(crate) fn supplied_reasoning_body<P: LlmProvider>(
    make: impl Fn(ProviderConfig) -> P,
    accepted: bool,
) -> serde_json::Value {
    make(local_provider_config().with_supplied_reasoning(accepted))
        .provider_request_snapshot(&supplied_reasoning_request(), false)["body"]
        .clone()
}

/// The base64 bytes of the image a tool returned in the image tests.
pub(crate) const RESULT_IMAGE: &str = "aW1hZ2UtYnl0ZXM=";

/// A tool round whose call returned two images: the most recent carried
/// with its bytes, an older one read as its text reference alone.
pub(crate) fn tool_result_image_request() -> CompletionRequest {
    let image = |path: &str, data: Option<&str>| swage_core::ToolResultImage {
        path: path.into(),
        media_type: "image/png".into(),
        width: Some(10),
        height: Some(10),
        data: data.map(str::to_owned),
    };
    let mut messages = vec![ChatMessage::new(Role::User, "Click the button.")];
    messages.extend(swage_core::build_tool_round_messages(
        &[swage_core::ToolCall {
            call_id: "call-1".into(),
            name: "browser_act".into(),
            arguments: serde_json::json!({"action": "click", "ref": "e1"}),
        }],
        &[swage_core::ToolResult {
            call_id: "call-1".into(),
            content: r#"{"images":[{"path":"/out/old.png"},{"path":"/out/new.png"}]}"#.into(),
            is_error: false,
        }],
        "",
    ));
    let results = messages.pop().expect("results").with_result_images(
        "call-1",
        vec![
            image("/out/old.png", None),
            image("/out/new.png", Some(RESULT_IMAGE)),
        ],
    );
    messages.push(results);
    CompletionRequest {
        messages,
        ..empty_completion_request()
    }
}

/// The body of the request the turn inspector shows for
/// [`tool_result_image_request`], from a provider `make` builds for a model
/// that `reads` images or not.
pub(crate) fn tool_result_image_body<P: LlmProvider>(
    make: impl Fn(ProviderConfig) -> P,
    reads: bool,
) -> serde_json::Value {
    make(local_provider_config().with_images_read(reads))
        .provider_request_snapshot(&tool_result_image_request(), false)["body"]
        .clone()
}

/// A local provider configuration for request-shape tests.
pub(crate) fn local_provider_config() -> ProviderConfig {
    ProviderConfig::new("key", "model", "http://localhost")
}

/// A local endpoint for tests that exercise the HTTP adapter end to end.
pub(crate) struct TestServer {
    address: std::net::SocketAddr,
    server: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    /// The base URL an OpenAI-compatible provider is configured with.
    pub(crate) fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // Wake accept if the provider made fewer requests than expected.
        // The empty connection then fails the request assertion.
        drop(std::net::TcpStream::connect(self.address));
        if let Some(server) = self.server.take()
            && server.join().is_err()
            && !std::thread::panicking()
        {
            panic!("the stream server failed");
        }
    }
}

pub(crate) fn serve_sse_once(body: String) -> TestServer {
    serve_http_once("200 OK", "text/event-stream", body)
}

pub(crate) fn serve_http_once(
    status: &'static str,
    content_type: &'static str,
    body: String,
) -> TestServer {
    serve_requests(1, move |_| (status, content_type, body.clone()))
}

pub(crate) fn serve_requests(
    count: usize,
    reply: impl Fn(serde_json::Value) -> (&'static str, &'static str, String) + Send + 'static,
) -> TestServer {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..count {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = length.trim().parse::<usize>().unwrap();
                }
            }
            let mut request = vec![0; content_length];
            reader.read_exact(&mut request).unwrap();
            drop(reader);
            let (status, content_type, body) = reply(serde_json::from_slice(&request).unwrap());
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    TestServer {
        address,
        server: Some(server),
    }
}

/// The id another provider gave a tool call, in a spelling Anthropic and
/// Chat Completions refuse.
pub(crate) const FOREIGN_CALL_ID: &str = "functions.file_read:0";

/// A conversation another provider's model held, as a turn on a model of
/// another provider is sent it: a reply that held only its provider's own
/// reasoning, two person's messages in a row, a tool round in the older
/// shape whose call id that provider wrote, and a notice delivered after
/// the round.
pub(crate) fn another_providers_conversation() -> CompletionRequest {
    let foreign_reasoning = swage_core::NativeReasoning {
        format: swage_core::NativeReasoningFormat::OpenaiResponses,
        provider: "elsewhere".into(),
        model: "elsewhere-model".into(),
        item: serde_json::json!({"type": "reasoning", "encrypted_content": "opaque"}),
    };
    CompletionRequest {
        messages: vec![
            ChatMessage::new(Role::System, "Be careful."),
            ChatMessage::new(Role::User, "Start."),
            ChatMessage::new(Role::Assistant, "").with_reasoning(vec![foreign_reasoning]),
            ChatMessage::new(Role::User, "Read a."),
            ChatMessage::new(Role::User, "Then say what it holds."),
            ChatMessage::assistant_tool_calls(
                "",
                vec![swage_core::ToolCall {
                    call_id: FOREIGN_CALL_ID.into(),
                    name: "file_read".into(),
                    arguments: serde_json::json!({"path": "a"}),
                }],
            ),
            ChatMessage::tool_result(FOREIGN_CALL_ID, "alpha"),
            ChatMessage::new(Role::User, "A notice."),
        ],
        ..empty_completion_request()
    }
}

/// A wrapper that passes every request and reads every reply, passing its
/// bytes on and stopping the call at the reply's end with
/// [`StopsAtEnd::REASON`].
#[derive(Debug, Default)]
pub(crate) struct StopsAtEnd;

impl StopsAtEnd {
    pub(crate) const REASON: &'static str = "The wrapper stopped the reply at its end.";
}

#[async_trait::async_trait]
impl crate::call_wrapper::CallWrapper for StopsAtEnd {
    async fn before_send(
        &self,
        call: crate::call_wrapper::OutgoingCall,
    ) -> Result<crate::call_wrapper::Admitted, crate::call_wrapper::CallStopped> {
        Ok(crate::call_wrapper::Admitted {
            reply: Some(Box::new(StoppingReader(call.provider))),
            ..Default::default()
        })
    }
}

struct StoppingReader(String);

#[async_trait::async_trait]
impl crate::call_wrapper::ReplyReader for StoppingReader {
    async fn head(
        &mut self,
        _: reqwest::StatusCode,
        _: &reqwest::header::HeaderMap,
    ) -> Result<bytes::Bytes, crate::call_wrapper::CallStopped> {
        Ok(bytes::Bytes::new())
    }

    async fn body(
        &mut self,
        bytes: bytes::Bytes,
    ) -> Result<bytes::Bytes, crate::call_wrapper::CallStopped> {
        Ok(bytes)
    }

    async fn end(&mut self) -> Result<bytes::Bytes, crate::call_wrapper::CallStopped> {
        Err(crate::call_wrapper::CallStopped {
            provider: self.0.clone(),
            reason: StopsAtEnd::REASON.to_owned(),
            address_refused: false,
        })
    }
}

/// An endpoint that takes connections, answers nothing and keeps whatever
/// reaches it, for a test that a request stopped before it left sends
/// nothing. A wrapped call opens its connection before its wrapper is
/// asked, so such a test needs an endpoint the connection can be made to.
pub(crate) struct Unanswering {
    address: std::net::SocketAddr,
    seen: Arc<std::sync::Mutex<Seen>>,
}

#[derive(Default)]
struct Seen {
    opened: usize,
    closed: usize,
    bytes: Vec<u8>,
    /// Whether the fixture's own connection has been accepted and closed.
    own_seen: bool,
}

/// What the fixture's own connection carries, and nothing else does.
const OWN_CONNECTION: &[u8] = b"UNANSWERING-FIXTURE-OWN-CONNECTION";

impl Unanswering {
    pub(crate) fn start() -> Self {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Seen::default()));
        let kept = Arc::clone(&seen);
        // The listener's thread ends with the test process.
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { return };
                let kept = Arc::clone(&kept);
                kept.lock().unwrap().opened += 1;
                std::thread::spawn(move || {
                    let mut buffer = [0_u8; 4096];
                    let mut carried = Vec::new();
                    loop {
                        match socket.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(read) => carried.extend_from_slice(&buffer[..read]),
                        }
                    }
                    let mut seen = kept.lock().unwrap();
                    if carried == OWN_CONNECTION {
                        seen.own_seen = true;
                    } else {
                        seen.bytes.extend(carried);
                    }
                    seen.closed += 1;
                });
            }
        });
        Self { address, seen }
    }

    pub(crate) fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Everything that reached the endpoint over `connections`
    /// connections, once each has been accepted and has closed; it fails
    /// the test where they have not after five seconds, or where there were
    /// more. A connection the client made can wait in the listener's queue
    /// before it is accepted, so how many are open at a moment says nothing
    /// of how many there are. The fixture makes a connection of its own,
    /// which it knows by what it carries; the listener accepts its queue
    /// in order, so once that one has been seen, every connection made
    /// before it has been accepted and counted.
    pub(crate) async fn received(&self, connections: usize) -> Vec<u8> {
        {
            use std::io::Write;
            let mut own =
                std::net::TcpStream::connect(self.address).expect("the endpoint takes connections");
            own.write_all(OWN_CONNECTION).expect("the endpoint reads");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            {
                let seen = self.seen.lock().unwrap();
                let (opened, closed) = (seen.opened - usize::from(seen.own_seen), seen.closed);
                if seen.own_seen && seen.opened == closed {
                    assert_eq!(
                        opened, connections,
                        "{opened} connection(s) made, {connections} expected"
                    );
                    return seen.bytes.clone();
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{opened} connection(s) made, {closed} closed, {connections} expected"
                );
            }
            // The test's runtime closes a dropped connection on a task of its
            // own, so the wait yields to it.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}
