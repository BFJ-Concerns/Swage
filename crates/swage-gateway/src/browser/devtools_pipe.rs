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

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::pipe;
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
        Ok(Self {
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
                to_client.send(Message::text(answer)).await?;
            }
            let _ = to_client.close().await;
            Ok(())
        };
        let commands = async {
            while let Some(message) = from_client.next().await {
                if let Message::Text(command) = message? {
                    send(&mut self.commands, command.as_bytes()).await?;
                }
            }
            Ok(())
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
