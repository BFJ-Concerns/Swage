use std::{collections::HashMap, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Mutex, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

use crate::{JsonRpcError, RequestId};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("app-server transport closed")]
    Closed,
    #[error("app-server request timed out: {method}")]
    Timeout { method: String },
    #[error("app-server returned {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("app-server returned malformed JSON: {0}")]
    Malformed(String),
}

#[derive(Debug, Clone)]
pub struct ServerEvent {
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone)]
pub struct ServerRequest {
    pub id: RequestId,
    pub method: String,
    pub params: Value,
}

/// What the app server sends about one thread, in the order it sent it.
#[derive(Debug, Clone)]
pub enum ThreadEvent {
    Notification(ServerEvent),
    Request(ServerRequest),
}

/// Who is listening to which thread. One app server carries every session's
/// threads, so nothing is delivered to a listener that did not ask for that
/// thread.
#[derive(Default)]
struct Routes {
    listeners: HashMap<String, Listener>,
    /// A thread another thread started, by the thread that started it: its
    /// events go to whoever is listening to its parent.
    parents: HashMap<String, String>,
    next_listener: u64,
    closed: bool,
}

struct Listener {
    id: u64,
    events: mpsc::UnboundedSender<ThreadEvent>,
}

impl Routes {
    fn listener(&self, thread_id: &str) -> Option<&Listener> {
        let mut thread_id = thread_id;
        // Bounded by the number of known threads, so a parent recorded in a
        // circle ends the walk.
        for _ in 0..=self.parents.len() {
            if let Some(listener) = self.listeners.get(thread_id) {
                return Some(listener);
            }
            thread_id = self.parents.get(thread_id)?;
        }
        None
    }

    /// Stop a listener's listening, and forget the threads only it heard. A
    /// listener that has been replaced leaves its successor in place.
    fn remove(&mut self, thread_id: &str, id: u64) {
        if self
            .listeners
            .get(thread_id)
            .is_none_or(|listener| listener.id != id)
        {
            return;
        }
        self.listeners.remove(thread_id);
        let unheard: Vec<String> = self
            .parents
            .keys()
            .filter(|child| self.listener(child).is_none())
            .cloned()
            .collect();
        for child in unheard {
            self.parents.remove(&child);
        }
    }

    /// Hand `event` to the listener of the thread it names, giving it back
    /// where nobody is listening.
    fn deliver(&mut self, event: ThreadEvent) -> Result<(), ThreadEvent> {
        if let ThreadEvent::Notification(notification) = &event
            && notification.method == "thread/started"
            && let Some(child) = notification.params.pointer("/thread/id")
            && let Some(parent) = notification.params.pointer("/thread/parentThreadId")
            && let (Some(child), Some(parent)) = (child.as_str(), parent.as_str())
            && self.listener(parent).is_some()
        {
            self.parents.insert(child.to_owned(), parent.to_owned());
        }
        let params = match &event {
            ThreadEvent::Notification(notification) => &notification.params,
            ThreadEvent::Request(request) => &request.params,
        };
        let listener = params
            .get("threadId")
            .or_else(|| params.pointer("/thread/id"))
            .and_then(Value::as_str)
            .and_then(|thread_id| self.listener(thread_id));
        match listener {
            Some(listener) => listener
                .events
                .send(event)
                .map_err(|mpsc::error::SendError(event)| event),
            None => Err(event),
        }
    }
}

type SharedRoutes = Arc<std::sync::Mutex<Routes>>;

fn lock(routes: &SharedRoutes) -> std::sync::MutexGuard<'_, Routes> {
    routes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One listener's events for a thread and the threads it starts. Dropping it
/// stops the listening: a request nobody has read is refused, and a
/// notification is discarded.
pub struct ThreadEvents {
    thread_id: String,
    id: u64,
    events: mpsc::UnboundedReceiver<ThreadEvent>,
    client: AppServerClient,
}

impl ThreadEvents {
    /// The thread's next event, or `None` once the transport has closed and
    /// everything sent before it closed has been read.
    pub async fn recv(&mut self) -> Option<ThreadEvent> {
        self.events.recv().await
    }
}

impl Drop for ThreadEvents {
    fn drop(&mut self) {
        lock(&self.client.routes).remove(&self.thread_id, self.id);
        // Nothing more can arrive, so these are the requests that came too
        // late to be read.
        while let Ok(event) = self.events.try_recv() {
            if let ThreadEvent::Request(request) = event {
                self.client.refuse_unheard(request);
            }
        }
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, ClientError>>>>>;

/// Multiplexed line-delimited JSON-RPC client.
#[derive(Clone)]
pub struct AppServerClient {
    /// Frames on their way to the server. One task writes them, so a caller
    /// that is stopped never leaves half a frame behind, and none waits on a
    /// server that has stopped reading.
    outgoing: mpsc::UnboundedSender<Vec<u8>>,
    pending: Pending,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    routes: SharedRoutes,
    closed: CancellationToken,
    timeout: Duration,
}

fn spawn_writer<W>(mut stdin: W) -> mpsc::UnboundedSender<Vec<u8>>
where
    W: AsyncWrite + Send + Unpin + 'static,
{
    let (outgoing, mut frames) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            let written = async {
                stdin.write_all(&frame).await?;
                stdin.flush().await
            };
            if let Err(error) = written.await {
                tracing::warn!(%error, "app-server input closed");
                return;
            }
        }
    });
    outgoing
}

impl AppServerClient {
    pub fn new<W, R>(stdin: W, stdout: R, timeout: Duration) -> Self
    where
        W: AsyncWrite + Send + Unpin + 'static,
        R: AsyncRead + Send + Unpin + 'static,
    {
        let closed = CancellationToken::new();
        let client = Self {
            outgoing: spawn_writer(stdin),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            routes: SharedRoutes::default(),
            closed,
            timeout,
        };
        client.spawn_reader(stdout);
        client
    }

    /// Listen to one thread and the threads it starts. The latest listener
    /// for a thread replaces an earlier one.
    pub fn subscribe_thread(&self, thread_id: &str) -> ThreadEvents {
        let (events, receiver) = mpsc::unbounded_channel();
        let mut routes = lock(&self.routes);
        routes.next_listener += 1;
        let id = routes.next_listener;
        // A transport that has closed sends nothing more, so the listener is
        // told so by a channel with no sender.
        if !routes.closed {
            routes
                .listeners
                .insert(thread_id.to_owned(), Listener { id, events });
        }
        drop(routes);
        ThreadEvents {
            thread_id: thread_id.to_owned(),
            id,
            events: receiver,
            client: self.clone(),
        }
    }

    pub async fn closed(&self) {
        self.closed.cancelled().await;
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        if let Err(error) =
            self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
        {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ClientError::Closed),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(ClientError::Timeout {
                    method: method.to_string(),
                })
            }
        }
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), ClientError> {
        self.send(&json!({"jsonrpc":"2.0", "method":method, "params":params}))
    }

    pub fn respond(&self, id: RequestId, result: Value) -> Result<(), ClientError> {
        self.send(&json!({"jsonrpc":"2.0", "id":id, "result":result}))
    }

    pub fn respond_error(
        &self,
        id: RequestId,
        code: i64,
        message: &str,
    ) -> Result<(), ClientError> {
        self.send(&json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message}}))
    }

    /// Refuse a request about a thread nobody is listening to: the server
    /// waits for an answer to every request it makes.
    fn refuse_unheard(&self, request: ServerRequest) {
        tracing::warn!(method = %request.method, "refusing an app-server request for a thread with no running turn");
        let _ = self.respond_error(request.id, -32601, "no turn is running on this thread");
    }

    fn send(&self, value: &Value) -> Result<(), ClientError> {
        let mut frame =
            serde_json::to_vec(value).map_err(|error| ClientError::Malformed(error.to_string()))?;
        frame.push(b'\n');
        self.outgoing.send(frame).map_err(|_| ClientError::Closed)
    }

    fn spawn_reader<R>(&self, stdout: R)
    where
        R: AsyncRead + Send + Unpin + 'static,
    {
        let pending = self.pending.clone();
        let routes = Arc::clone(&self.routes);
        let client = self.clone();
        let closed = self.closed.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    tracing::warn!(frame = %line, "ignoring malformed app-server frame");
                    continue;
                };
                if let Some(id) = frame.get("id").and_then(Value::as_u64)
                    && (frame.get("result").is_some() || frame.get("error").is_some())
                {
                    if let Some(tx) = pending.lock().await.remove(&id) {
                        let result = match frame.get("error") {
                            Some(error) => serde_json::from_value::<JsonRpcError>(error.clone())
                                .map(|error| {
                                    Err(ClientError::Rpc {
                                        code: error.code,
                                        message: error.message,
                                    })
                                })
                                .unwrap_or_else(|error| {
                                    Err(ClientError::Malformed(error.to_string()))
                                }),
                            None => Ok(frame.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(result);
                    }
                    continue;
                }
                let Some(method) = frame.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let params = frame.get("params").cloned().unwrap_or(Value::Null);
                let method = method.to_owned();
                let event = match frame.get("id") {
                    Some(id) => match serde_json::from_value::<RequestId>(id.clone()) {
                        Ok(id) => ThreadEvent::Request(ServerRequest { id, method, params }),
                        Err(_) => continue,
                    },
                    None => ThreadEvent::Notification(ServerEvent { method, params }),
                };
                let undelivered = lock(&routes).deliver(event).err();
                if let Some(ThreadEvent::Request(request)) = undelivered {
                    client.refuse_unheard(request);
                }
            }
            {
                let mut routes = lock(&routes);
                routes.closed = true;
                routes.listeners.clear();
            }
            let mut pending = pending.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(ClientError::Closed));
            }
            closed.cancel();
        });
    }
}
