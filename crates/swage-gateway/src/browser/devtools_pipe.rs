//! The gateway's connection to the browser it drives.
//!
//! Whoever speaks the DevTools protocol to a browser has it read and write
//! files and open pages, this gateway's own among them, as the person whose
//! machine it runs on. A debugging port offers that to every program on the
//! machine, a sandboxed command included, so the browser is given none: it
//! speaks over a pair of pipes only the gateway holds.
//!
//! The DevTools client takes a WebSocket address and nothing else, so the
//! pipes are joined to one: a loopback listener that admits a single client,
//! the one that knows the path made for it, and closes as that client
//! connects.
//!
//! The gateway also listens for windows and for the origins of frames
//! Chromium runs in separate processes. A window can put up a message box
//! as it loads. Chromium tells of a box once, as it opens, to whoever is
//! listening then. The client first asks several things of the window,
//! none of which is answered under a box. So each window is held before
//! anything in it runs ([`DevToolsPipe::hold_windows`]), over a session the
//! client never sees.
//!
//! A window that may not know its opener, as a link to a new tab opens, runs
//! apart from it. Chromium starts nothing that could answer the client there
//! until the window is let go, so it is not held, and a box it puts up in its
//! first moments goes unheard.

use super::message_box::ListenedPages;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::target::TargetId;
use chromiumoxide::cdp::js_protocol::runtime::{
    EventExecutionContextCreated, EventExecutionContextDestroyed,
};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::pipe;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
};
use tokio_util::sync::CancellationToken;

/// Where a browser started with `--remote-debugging-pipe` reads commands and
/// writes answers.
const BROWSER_READS: RawFd = 3;
const BROWSER_WRITES: RawFd = 4;

/// What ends each message on the pipes.
const MESSAGE_END: u8 = 0;

/// How long the DevTools client may take to connect to the listener made
/// for it.
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The gateway's ends of a browser's pipes.
pub(super) struct DevToolsPipe {
    commands: pipe::Sender,
    answers: BufReader<pipe::Receiver>,
    windows: Windows,
    control: mpsc::UnboundedReceiver<Value>,
}

/// What of the browser's answers is for the pipe itself.
struct Windows {
    /// The browser session (None) and the page each page or frame
    /// session belongs to, however deeply the frames are nested.
    sessions: HashMap<String, Option<TargetId>>,
    pages: ListenedPages,
    opened: Option<mpsc::UnboundedSender<OpenedWindow>>,
    control: mpsc::UnboundedSender<Value>,
}

/// A window that a page has opened.
pub(super) struct OpenedWindow {
    pub(super) window: TargetId,
    pub(super) opener: TargetId,
    /// Nothing in the window runs until this is dropped. One that runs apart
    /// from its opener is not held.
    _held: Option<Held>,
}

struct Held {
    session: String,
    control: mpsc::UnboundedSender<Value>,
}

impl Drop for Held {
    fn drop(&mut self) {
        // With the pipe gone, so is the window.
        let _ = self.control.send(json!({
            "id": 0, "sessionId": self.session, "method": "Runtime.runIfWaitingForDebugger",
        }));
    }
}

/// As much of the browser's message as says whose it is.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "method", content = "params")]
enum OfWindows {
    #[serde(rename = "Target.attachedToTarget", rename_all = "camelCase")]
    Attached {
        session_id: String,
        target_info: AttachedTarget,
        waiting_for_debugger: bool,
    },
    #[serde(rename = "Target.detachedFromTarget", rename_all = "camelCase")]
    Detached { session_id: String },
    #[serde(rename = "Runtime.executionContextCreated")]
    Created(EventExecutionContextCreated),
    #[serde(rename = "Runtime.executionContextDestroyed")]
    Destroyed(EventExecutionContextDestroyed),
    #[serde(rename = "Runtime.executionContextsCleared")]
    Cleared {},
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachedTarget {
    target_id: TargetId,
    opener_id: Option<TargetId>,
    #[serde(default)]
    can_access_opener: bool,
}

impl Windows {
    /// Whether `answer` is for the client, having done what one about a
    /// window asks for.
    fn passes_on(&mut self, answer: &str) -> bool {
        if self.sessions.is_empty() {
            return true;
        }
        let Some(session) = serde_json::from_str::<Envelope>(answer)
            .ok()
            .and_then(|envelope| envelope.session_id)
        else {
            return true;
        };
        let Some(owner) = self.sessions.get(&session).cloned() else {
            return true;
        };
        let boxes = || owner.as_ref().and_then(|page| self.pages.of(page));
        match serde_json::from_str(answer) {
            Ok(OfWindows::Attached {
                session_id,
                target_info,
                waiting_for_debugger,
            }) => {
                // Each session hears only its immediate children. Subscribe
                // before releasing the document, including on a frame that
                // may itself hold a frame in another process.
                let page = owner.as_ref().unwrap_or(&target_info.target_id);
                self.sessions.insert(session_id.clone(), Some(page.clone()));
                let _ = self.control.send(json!({
                    "id": 1, "sessionId": session_id, "method": "Target.setAutoAttach",
                    "params": { "autoAttach": true, "waitForDebuggerOnStart": true,
                        "flatten": true, "filter": [{ "type": "iframe" }] },
                }));
                let held = waiting_for_debugger.then(|| Held {
                    session: session_id.clone(),
                    control: self.control.clone(),
                });
                // Only the browser session attaches to pages. The client
                // already hears those pages' contexts, but not a frame's.
                if owner.is_some() {
                    let _ = self.control.send(json!({
                        "id": 2, "sessionId": session_id, "method": "Runtime.enable",
                    }));
                    return false;
                }
                if let Some((opener, opened)) = target_info.opener_id.zip(self.opened.as_ref()) {
                    // Remember whose site decision applies before letting
                    // even a window that runs apart make its first request.
                    self.pages.opened(&opener, &target_info.target_id);
                    drop(opened.send(OpenedWindow {
                        window: target_info.target_id,
                        opener,
                        _held: held.filter(|_| target_info.can_access_opener),
                    }));
                }
            }
            Ok(OfWindows::Detached { session_id }) => {
                if let Some(Some(page)) = self.sessions.remove(&session_id)
                    && let Some(boxes) = self.pages.of(&page)
                {
                    boxes.forget_contexts(&session_id, None);
                }
            }
            Ok(OfWindows::Created(event)) => {
                if let Some(boxes) = boxes() {
                    boxes.created_context(&event, Some(&session));
                }
            }
            Ok(OfWindows::Destroyed(event)) => {
                if let Some(boxes) = boxes() {
                    boxes.forget_contexts(&session, Some(&event.execution_context_unique_id));
                }
            }
            Ok(OfWindows::Cleared {}) => {
                if let Some(boxes) = boxes() {
                    boxes.forget_contexts(&session, None);
                }
            }
            // The answer to one of the pipe's own commands.
            Err(_) => {}
        }
        false
    }
}

impl DevToolsPipe {
    /// Have the browser `command` starts speak DevTools over pipes, and
    /// return the gateway's ends.
    pub(super) fn attach(command: &mut tokio::process::Command) -> std::io::Result<Self> {
        let (browser_reads, commands) = std::io::pipe()?;
        let (answers, browser_writes) = std::io::pipe()?;
        let browser_reads = clear_of_the_browsers(&browser_reads)?;
        let browser_writes = clear_of_the_browsers(&browser_writes)?;
        command.arg("--remote-debugging-pipe");
        // SAFETY: the hook runs in the forked child before exec and calls
        // only `dup2`, which is async-signal-safe. It owns both
        // descriptors, so they are open whenever the command is started.
        unsafe {
            command.pre_exec(move || {
                for (held, given) in [
                    (&browser_reads, BROWSER_READS),
                    (&browser_writes, BROWSER_WRITES),
                ] {
                    if libc::dup2(held.as_raw_fd(), given) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let (control, commands_to_send) = mpsc::unbounded_channel();
        Ok(Self {
            windows: Windows {
                sessions: HashMap::new(),
                pages: ListenedPages::default(),
                opened: None,
                control,
            },
            control: commands_to_send,
            commands: pipe::Sender::from_owned_fd(commands.into())?,
            answers: BufReader::new(pipe::Receiver::from_owned_fd(answers.into())?),
        })
    }

    /// Wait for the browser to answer its first command.
    pub(super) async fn ready(&mut self) -> std::io::Result<()> {
        send(
            &mut self.commands,
            br#"{"id":0,"method":"Browser.getVersion"}"#,
        )
        .await?;
        match receive(&mut self.answers).await? {
            Some(_) => Ok(()),
            None => Err(std::io::ErrorKind::UnexpectedEof.into()),
        }
    }

    pub(super) fn listened_pages(&self) -> ListenedPages {
        self.windows.pages.clone()
    }

    /// Tell of each window that a page opens from here on, held where it can
    /// be.
    pub(super) async fn hold_windows(
        &mut self,
    ) -> std::io::Result<mpsc::UnboundedReceiver<OpenedWindow>> {
        let attach = json!({ "id": 0, "method": "Target.attachToBrowserTarget" });
        send(&mut self.commands, attach.to_string().as_bytes()).await?;
        let session = loop {
            let answer = receive(&mut self.answers)
                .await?
                .ok_or(std::io::ErrorKind::UnexpectedEof)?;
            let answer: Value = serde_json::from_str(&answer)?;
            if answer["id"] == 0 {
                break answer["result"]["sessionId"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| std::io::Error::other(answer["error"].to_string()))?;
            }
        };
        let hold = json!({
            "id": 0,
            "sessionId": session,
            "method": "Target.setAutoAttach",
            "params": {
                "autoAttach": true,
                "waitForDebuggerOnStart": true,
                "flatten": true,
                "filter": [{ "type": "page" }],
            },
        });
        send(&mut self.commands, hold.to_string().as_bytes()).await?;
        self.windows.sessions.insert(session, None);
        let (tell, opened) = mpsc::unbounded_channel();
        self.windows.opened = Some(tell);
        Ok(opened)
    }

    /// The WebSocket address of this pipe, good for one connection. The
    /// connection closes when the browser does, and the browser when the
    /// connection does; `closed` is cancelled then, since the DevTools client
    /// goes on waiting for answers after its connection has closed.
    pub(super) async fn into_address(self, closed: CancellationToken) -> std::io::Result<String> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        // Two random UUIDs hold 244 random bits.
        let path = format!(
            "/{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let url = format!("ws://{address}{path}");
        tokio::spawn(async move {
            let _closed = closed.drop_guard();
            match tokio::time::timeout(CLIENT_CONNECT_TIMEOUT, admit_one(listener, path)).await {
                Ok(Some(client)) => {
                    if let Err(error) = self.join(client).await {
                        tracing::debug!(%error, "the browser's DevTools connection ended with an error");
                    }
                }
                Ok(None) | Err(_) => {
                    tracing::warn!("the DevTools client did not connect to the browser's pipe");
                }
            }
        });
        Ok(url)
    }

    async fn join(
        mut self,
        client: Client,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (mut to_client, mut from_client) = client.split();
        let answers = async {
            while let Some(answer) = receive(&mut self.answers).await? {
                if self.windows.passes_on(&answer) {
                    to_client.send(Message::text(answer)).await?;
                }
            }
            let _ = to_client.close().await;
            Ok(())
        };
        let commands = async {
            loop {
                tokio::select! {
                    message = from_client.next() => match message {
                        Some(message) => {
                            if let Message::Text(command) = message? {
                                send(&mut self.commands, command.as_bytes()).await?;
                            }
                        }
                        None => return Ok(()),
                    },
                    Some(command) = self.control.recv() => {
                        send(&mut self.commands, command.to_string().as_bytes()).await?;
                    }
                }
            }
        };
        tokio::select! {
            ended = answers => ended,
            ended = commands => ended,
        }
    }
}

type Client = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// The first client to ask for `path`. One that asks for anything else is
/// refused, and one that asks for nothing holds up nobody else.
async fn admit_one(listener: tokio::net::TcpListener, path: String) -> Option<Client> {
    let mut asking = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.ok()?;
                asking.spawn(shake_hands(stream, path.clone()));
            }
            Some(answered) = asking.join_next() => {
                if let Ok(Some(client)) = answered {
                    return Some(client);
                }
            }
        }
    }
}

async fn shake_hands(stream: tokio::net::TcpStream, path: String) -> Option<Client> {
    // The error is tungstenite's own response type.
    #[allow(clippy::result_large_err)]
    let only_its_client = move |request: &Request, response: Response| {
        if request.uri().path() == path {
            Ok(response)
        } else {
            let mut refusal = ErrorResponse::new(None);
            *refusal.status_mut() = StatusCode::NOT_FOUND;
            Err(refusal)
        }
    };
    // A screenshot or a page's text is one message, of any length.
    let unbounded = WebSocketConfig::default()
        .max_message_size(None)
        .max_frame_size(None);
    tokio_tungstenite::accept_hdr_async_with_config(stream, only_its_client, Some(unbounded))
        .await
        .ok()
}

async fn send(commands: &mut pipe::Sender, command: &[u8]) -> std::io::Result<()> {
    commands.write_all(command).await?;
    commands.write_all(&[MESSAGE_END]).await
}

/// The browser's next message, or none once it has closed its end.
async fn receive(answers: &mut BufReader<pipe::Receiver>) -> std::io::Result<Option<String>> {
    let mut message = Vec::new();
    answers.read_until(MESSAGE_END, &mut message).await?;
    if message.pop() != Some(MESSAGE_END) {
        return Ok(None);
    }
    String::from_utf8(message)
        .map(Some)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// A copy of `end` numbered past the descriptors the browser is given, so
/// that giving it one never closes the other.
fn clear_of_the_browsers(end: &impl AsRawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: `end` is open, and the descriptor returned is new and owned
    // by nothing else.
    unsafe {
        let copy = libc::fcntl(end.as_raw_fd(), libc::F_DUPFD_CLOEXEC, BROWSER_WRITES + 1);
        if copy < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(copy))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::connect_async;

    /// A program that speaks as a browser's end of the pipes does: it sends
    /// back each message it is given.
    fn echoing() -> (tokio::process::Child, DevToolsPipe) {
        let mut command = tokio::process::Command::new("sh");
        // `sh` takes the flag as `$0`.
        command.args(["-c", "exec cat <&3 >&4"]).kill_on_drop(true);
        let pipe = DevToolsPipe::attach(&mut command).unwrap();
        (command.spawn().unwrap(), pipe)
    }

    #[tokio::test]
    async fn one_client_that_knows_the_path_speaks_to_the_browser_and_no_other_can() {
        let (_browser, mut pipe) = echoing();
        pipe.ready().await.unwrap();
        let url = pipe.into_address(CancellationToken::new()).await.unwrap();
        let address = url
            .trim_start_matches("ws://")
            .split('/')
            .next()
            .unwrap()
            .to_owned();

        // Silent, and first in the queue.
        let _silent = tokio::net::TcpStream::connect(&address).await.unwrap();
        for path in ["", "/json/version", "/devtools/browser"] {
            assert!(
                connect_async(format!("ws://{address}{path}"))
                    .await
                    .is_err()
            );
        }

        let (mut client, _) = connect_async(&url).await.unwrap();
        let long = format!(r#"{{"id":1,"text":"{}"}}"#, "é".repeat(400_000));
        client.send(Message::text(long.clone())).await.unwrap();
        assert_eq!(client.next().await.unwrap().unwrap(), Message::text(long));

        assert!(connect_async(&url).await.is_err(), "the address is spent");
    }

    fn opened(windows: &mut Windows) -> mpsc::UnboundedReceiver<OpenedWindow> {
        let (tell, opened) = mpsc::unbounded_channel();
        windows.sessions.insert("own".to_owned(), None);
        windows.opened = Some(tell);
        opened
    }

    fn attached(session: &str, opener: Option<&str>, knows_opener: bool) -> String {
        let mut target = json!({
            "targetId": "window",
            "type": "page",
            "canAccessOpener": knows_opener,
        });
        if let Some(opener) = opener {
            target["openerId"] = json!(opener);
        }
        json!({
            "method": "Target.attachedToTarget",
            "params": { "sessionId": session, "targetInfo": target, "waitingForDebugger": true },
            "sessionId": "own",
        })
        .to_string()
    }

    fn check_frame_subscription(pipe: &mut DevToolsPipe) {
        let command = pipe.control.try_recv().unwrap();
        assert_eq!(command["method"], "Target.setAutoAttach");
        assert_eq!(command["params"]["filter"], json!([{ "type": "iframe" }]));
    }

    #[tokio::test]
    async fn a_window_is_held_until_it_is_let_go_and_the_client_hears_nothing_of_it() {
        let mut command = tokio::process::Command::new("true");
        let mut pipe = DevToolsPipe::attach(&mut command).unwrap();
        let mut opened = opened(&mut pipe.windows);

        assert!(!pipe.windows.passes_on(&attached("s1", Some("page"), true)));
        let window = opened.try_recv().unwrap();
        assert_eq!(window.opener, TargetId::new("page"));
        check_frame_subscription(&mut pipe);
        assert!(pipe.control.try_recv().is_err(), "still held");
        assert!(
            !pipe
                .windows
                .passes_on(r#"{"id":0,"result":{},"sessionId":"s1"}"#)
        );
        drop(window);
        assert_eq!(pipe.control.try_recv().unwrap()["sessionId"], "s1");

        // A page the gateway opened itself waits for nobody.
        assert!(!pipe.windows.passes_on(&attached("s2", None, false)));
        assert!(opened.try_recv().is_err());
        check_frame_subscription(&mut pipe);
        assert_eq!(pipe.control.try_recv().unwrap()["sessionId"], "s2");

        // Nor does a window apart from its opener, which is told of.
        let apart = attached("s4", Some("page"), false);
        assert!(!pipe.windows.passes_on(&apart));
        check_frame_subscription(&mut pipe);
        assert_eq!(pipe.control.try_recv().unwrap()["sessionId"], "s4");
        assert_eq!(opened.try_recv().unwrap().opener, TargetId::new("page"));

        for client in [
            r#"{"id":4,"result":{},"sessionId":"the client's"}"#,
            r#"{"id":4,"result":{"sessionId":"own"}}"#,
        ] {
            assert!(pipe.windows.passes_on(client), "{client}");
        }

        let gone = r#"{"method":"Target.detachedFromTarget","params":{"sessionId":"s1"},"sessionId":"own"}"#;
        assert!(!pipe.windows.passes_on(gone));
        assert!(!pipe.windows.sessions.contains_key("s1"));

        drop(opened);
        assert!(!pipe.windows.passes_on(&attached("s3", Some("page"), true)));
        check_frame_subscription(&mut pipe);
        assert_eq!(
            pipe.control.try_recv().unwrap()["sessionId"],
            "s3",
            "nobody was left to hold it"
        );
    }

    #[tokio::test]
    async fn the_connection_closes_when_the_browser_exits() {
        let (mut browser, pipe) = echoing();
        let url = pipe.into_address(CancellationToken::new()).await.unwrap();
        let (mut client, _) = connect_async(&url).await.unwrap();
        browser.kill().await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(message)) = client.next().await {
                assert!(message.is_close(), "{message:?}");
            }
        });
        ended.await.expect("the client is told the browser is gone");
    }

    #[tokio::test]
    async fn a_browser_that_exits_without_answering_is_not_ready() {
        let mut command = tokio::process::Command::new("true");
        let mut pipe = DevToolsPipe::attach(&mut command).unwrap();
        let _ = command.spawn().unwrap().wait().await;
        // The command holds the browser's ends until it is dropped.
        drop(command);
        assert!(pipe.ready().await.is_err());
    }
}
