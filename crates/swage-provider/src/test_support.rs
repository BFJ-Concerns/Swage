use swage_core::CompletionRequest;

use crate::ProviderConfig;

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

/// A local provider configuration for request-shape tests.
pub(crate) fn local_provider_config() -> ProviderConfig {
    ProviderConfig::new("key", "model", "http://localhost")
}

/// A local endpoint that answers one request with `body` as an event
/// stream, for tests that drive a provider's stream end to end.
pub(crate) struct OneStreamServer {
    address: std::net::SocketAddr,
    server: Option<std::thread::JoinHandle<()>>,
}

impl OneStreamServer {
    /// The base URL an OpenAI-compatible provider is configured with.
    pub(crate) fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }
}

impl Drop for OneStreamServer {
    fn drop(&mut self) {
        if let Some(server) = self.server.take()
            && server.join().is_err()
            && !std::thread::panicking()
        {
            panic!("the stream server failed");
        }
    }
}

pub(crate) fn serve_sse_once(body: String) -> OneStreamServer {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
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
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    OneStreamServer {
        address,
        server: Some(server),
    }
}
