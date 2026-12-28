//! Whether a call's record says its request went out, compared with what the
//! server it was for received, wherever the call was cut short.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};
use swage_core::{CompletionRequest, StreamChunk, ToolCompletionRequest};
use swage_provider::anthropic::AnthropicProvider;
use swage_provider::google::GoogleProvider;
use swage_provider::openai::OpenAiProvider;
use swage_provider::responses::ResponsesProvider;
use swage_provider::{
    Admitted, CallStopped, CallWrapper, LlmProvider, OutgoingCall, ProviderConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::RecordingProvider;
use super::corrected_request_tests::{REFUSAL, completions, recorded, recording, request};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Asked {
    Whole,
    WithTools,
    Streamed,
}

const EVERY_WAY: [Asked; 3] = [Asked::Whole, Asked::WithTools, Asked::Streamed];

fn tool_request() -> ToolCompletionRequest {
    let CompletionRequest { messages, .. } = request();
    ToolCompletionRequest {
        messages,
        model: None,
        max_tokens: None,
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    }
}

/// Ask for a reply and read it to its end.
async fn ask(provider: &RecordingProvider, asked: Asked) {
    match asked {
        Asked::Whole => drop(provider.complete(request()).await),
        Asked::WithTools => drop(provider.complete_with_tools(tool_request()).await),
        Asked::Streamed => {
            let _: Vec<StreamChunk> = provider.stream(request()).collect().await;
        }
    }
}

/// Ask for a reply and go away once `until` resolves.
async fn ask_until(provider: &RecordingProvider, asked: Asked, until: impl Future<Output = ()>) {
    tokio::select! {
        () = ask(provider, asked) => panic!("{asked:?}: the call ended by itself"),
        outcome = tokio::time::timeout(Duration::from_secs(20), until) => outcome.unwrap(),
    }
}

/// A server that tells of each connection made to it and of each request it
/// has received in full, and leaves both unanswered. The first request is
/// refused where `refusing`.
async fn silent_server(refusing: bool) -> (String, UnboundedReceiver<()>, UnboundedReceiver<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (connected, connections) = unbounded_channel();
    let (received, requests) = unbounded_channel();
    let refuses = Arc::new(AtomicBool::new(refusing));
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = connected.send(());
            let (received, refuses) = (received.clone(), Arc::clone(&refuses));
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                while let Ok(read @ 1..) = socket.read_buf(&mut bytes).await {
                    let _ = read;
                    if whole_body(&bytes).is_none() {
                        continue;
                    }
                    let _ = received.send(());
                    if refuses.swap(false, Ordering::SeqCst) {
                        refuse(&mut socket).await;
                        return;
                    }
                }
            });
        }
    });
    (address.to_string(), connections, requests)
}

/// Refuse a request for what either protocol that corrects one can leave out.
async fn refuse(socket: &mut tokio::net::TcpStream) {
    let refusal = json!({"error": {"message": REFUSAL, "param": "reasoning.summary"}}).to_string();
    let reply = format!(
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{refusal}",
        refusal.len()
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
}

/// The JSON body of an HTTP request, once all of it has arrived.
fn whole_body(bytes: &[u8]) -> Option<Value> {
    let head = bytes.windows(4).position(|window| window == b"\r\n\r\n")? + 4;
    serde_json::from_slice(&bytes[head..]).ok()
}

fn says_sent(records: &[Value]) -> Vec<bool> {
    records
        .iter()
        .map(|record| {
            assert_eq!(
                record["request"].is_null(),
                record["sent"] == false,
                "a request is shown for a call that went out, and for no other: {record:#}"
            );
            record["sent"].as_bool().unwrap()
        })
        .collect()
}

/// Every protocol a request is sent in, with a model that reasons, which the
/// Responses protocol asks for a summary its endpoint can refuse.
#[derive(Clone, Copy, Debug)]
enum Protocol {
    Chat,
    Responses,
    Anthropic,
    Google,
}

fn speaking(
    protocol: Protocol,
    address: &str,
    wrapper: Option<Arc<dyn CallWrapper>>,
) -> Arc<dyn LlmProvider> {
    let config = ProviderConfig::new("key", "gpt-5", format!("http://{address}/v1"))
        .with_call_wrapper(wrapper);
    match protocol {
        Protocol::Chat => Arc::new(OpenAiProvider::from_config(config)),
        Protocol::Responses => Arc::new(ResponsesProvider::from_config(config)),
        Protocol::Anthropic => Arc::new(AnthropicProvider::from_config(config)),
        Protocol::Google => Arc::new(GoogleProvider::from_config(config)),
    }
}

/// Follows a request no further than letting it go, which has it sent on a
/// connection opened for it alone.
#[derive(Debug)]
struct LetsEveryRequestGo;

#[async_trait::async_trait]
impl CallWrapper for LetsEveryRequestGo {
    async fn before_send(&self, _: OutgoingCall) -> Result<Admitted, CallStopped> {
        Ok(Admitted::default())
    }
}

fn with_and_without_a_wrapper() -> [Option<Arc<dyn CallWrapper>>; 2] {
    [None, Some(Arc::new(LetsEveryRequestGo))]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_to_a_server_that_refuses_the_connection_is_not_sent() {
    for protocol in [
        Protocol::Chat,
        Protocol::Responses,
        Protocol::Anthropic,
        Protocol::Google,
    ] {
        for wrapper in with_and_without_a_wrapper() {
            for asked in EVERY_WAY {
                let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let address = closed.local_addr().unwrap().to_string();
                drop(closed);
                let (provider, storage) = recording(speaking(protocol, &address, wrapper.clone()));
                ask(&provider, asked).await;
                assert_eq!(
                    says_sent(&completions(&storage).await),
                    [false],
                    "{protocol:?}, {asked:?}, {wrapper:?}"
                );
            }
        }
    }
}

/// A server that refuses the one request it takes, by when it accepts no
/// further connection.
async fn refuses_one_request_and_goes() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        drop(listener);
        let mut bytes = Vec::new();
        while whole_body(&bytes).is_none() {
            assert_ne!(socket.read_buf(&mut bytes).await.unwrap(), 0);
        }
        refuse(&mut socket).await;
    });
    address.to_string()
}

/// The correction of a refused request never reaches a server that has gone
/// by then, whatever its failure is reported as.
#[tokio::test(flavor = "multi_thread")]
async fn a_correction_whose_connection_is_refused_is_not_sent() {
    for protocol in [Protocol::Chat, Protocol::Responses] {
        for wrapper in with_and_without_a_wrapper() {
            for asked in EVERY_WAY {
                let address = refuses_one_request_and_goes().await;
                let (provider, storage) = recording(speaking(protocol, &address, wrapper.clone()));
                ask(&provider, asked).await;
                assert_eq!(
                    says_sent(&completions(&storage).await),
                    [true, false],
                    "{protocol:?}, {asked:?}, {wrapper:?}"
                );
            }
        }
    }
}

/// The server accepts the connection and never answers its TLS handshake, so
/// no request can reach it.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_stopped_while_it_connects_is_not_sent() {
    for asked in EVERY_WAY {
        let (address, mut connections, _requests) = silent_server(false).await;
        let (provider, storage) = recorded(&format!("https://{address}/v1"), None);
        ask_until(&provider, asked, async {
            connections.recv().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        })
        .await;
        assert_eq!(
            says_sent(&completions(&storage).await),
            [false],
            "{asked:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_stopped_once_the_server_has_its_request_is_sent() {
    for asked in EVERY_WAY {
        let (address, _connections, mut requests) = silent_server(false).await;
        let (provider, storage) = recorded(&format!("http://{address}/v1"), None);
        ask_until(&provider, asked, async {
            requests.recv().await.unwrap();
        })
        .await;
        assert_eq!(says_sent(&completions(&storage).await), [true], "{asked:?}");
    }
}

/// Holds every request until its caller has gone.
#[derive(Debug, Default)]
struct HoldsEveryRequest(tokio::sync::Notify);

#[async_trait::async_trait]
impl CallWrapper for HoldsEveryRequest {
    async fn before_send(&self, _: OutgoingCall) -> Result<Admitted, CallStopped> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_stopped_while_a_wrapper_holds_its_request_is_not_sent() {
    for asked in EVERY_WAY {
        let (address, _connections, mut requests) = silent_server(false).await;
        let holds = Arc::new(HoldsEveryRequest::default());
        let (provider, storage) = recorded(
            &format!("http://{address}/v1"),
            Some(Arc::clone(&holds) as Arc<dyn CallWrapper>),
        );
        ask_until(&provider, asked, holds.0.notified()).await;
        assert_eq!(
            says_sent(&completions(&storage).await),
            [false],
            "{asked:?}"
        );
        assert!(requests.try_recv().is_err(), "{asked:?}");
    }
}

/// Lets the first request go and holds the one that corrects it.
#[derive(Debug, Default)]
struct HoldsTheCorrection {
    let_go: AtomicBool,
    holding: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl CallWrapper for HoldsTheCorrection {
    async fn before_send(&self, _: OutgoingCall) -> Result<Admitted, CallStopped> {
        if !self.let_go.swap(true, Ordering::SeqCst) {
            return Ok(Admitted::default());
        }
        self.holding.notify_one();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_correction_stopped_while_a_wrapper_holds_it_is_not_sent() {
    for protocol in [Protocol::Chat, Protocol::Responses] {
        for asked in EVERY_WAY {
            let (address, _connections, mut requests) = silent_server(true).await;
            let holds = Arc::new(HoldsTheCorrection::default());
            let wrapper = Arc::clone(&holds) as Arc<dyn CallWrapper>;
            let (provider, storage) = recording(speaking(protocol, &address, Some(wrapper)));
            ask_until(&provider, asked, holds.holding.notified()).await;
            assert_eq!(
                says_sent(&completions(&storage).await),
                [true, false],
                "{protocol:?}, {asked:?}"
            );
            assert!(requests.try_recv().is_ok());
            assert!(requests.try_recv().is_err(), "{protocol:?}, {asked:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_dropped_before_it_is_read_is_not_sent() {
    let (address, _connections, mut requests) = silent_server(false).await;
    let (provider, storage) = recorded(&format!("http://{address}/v1"), None);
    drop(provider.stream(request()));
    assert_eq!(says_sent(&completions(&storage).await), [false]);
    assert!(requests.try_recv().is_err());
}

/// The reader stops between hearing that its request was refused and
/// hearing that the corrected one was on its way, by when the server has
/// both.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_stopped_as_it_hears_of_a_refusal_says_the_correction_was_sent() {
    let (address, _connections, mut requests) = silent_server(true).await;
    let (provider, storage) = recorded(&format!("http://{address}/v1"), None);
    let mut stream = provider.stream(request());
    while !matches!(
        stream.next().await.expect("a refusal is told"),
        StreamChunk::ProviderRequestRefused { .. }
    ) {}
    requests.recv().await.unwrap();
    requests.recv().await.unwrap();
    drop(stream);
    assert_eq!(says_sent(&completions(&storage).await), [true, true]);
}

/// A reader slow to read has a call recorded for every request the server
/// received, though it never heard that the first was refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_stopped_before_it_hears_of_a_refusal_records_both_requests() {
    let (address, _connections, mut requests) = silent_server(true).await;
    let (provider, storage) = recorded(&format!("http://{address}/v1"), None);
    let mut stream = provider.stream(request());
    stream.next().await.unwrap();
    requests.recv().await.unwrap();
    requests.recv().await.unwrap();
    drop(stream);
    assert_eq!(says_sent(&completions(&storage).await), [true, true]);
}
