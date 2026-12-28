use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{JsonRpcError, RequestId};

/// How long the person is given to finish a sign-in. The server says nothing
/// of one they gave up.
const SIGN_IN_LIMIT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("Codex's app server has stopped")]
    Closed,
    /// It was taken back before the server was sent it ([`Withdrawal`]).
    #[error("the request was withdrawn before Codex was sent it")]
    Withdrawn,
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
    /// The server is being asked to stop what goes on on the thread
    /// ([`AppServerClient::mark_stop`]): it sent what comes before this
    /// without knowing of that.
    StopAsked,
}

/// Who is listening to which thread. One app server carries every session's
/// threads, so nothing is delivered to a listener that did not ask for that
/// thread.
#[derive(Default)]
struct Routes {
    listeners: HashMap<String, Listener>,
    /// The turns that listened-to threads have started, with the thread each
    /// runs on.
    turns: HashMap<String, String>,
    /// The threads working on behalf of a turn of another thread, with that
    /// thread: their events go to whoever is listening to it. The server
    /// announces no such thread; it names the turn being worked for on each
    /// turn the thread starts.
    workers: HashMap<String, String>,
    /// The threads started over this connection, each with what the server
    /// answered as it started it.
    started: HashMap<String, Value>,
    /// The turns the server has said began, or ended.
    announced: HashSet<String>,
    /// Who is told of each turn that begins on a thread
    /// ([`AppServerClient::turns_begun_on`]).
    begun: HashMap<String, mpsc::UnboundedSender<String>>,
    /// The sign-ins begun over this connection and not finished, with when
    /// each began. Only the server that began one can finish it.
    sign_ins: HashMap<String, Instant>,
    next_listener: u64,
    closed: bool,
}

struct Listener {
    id: u64,
    events: mpsc::UnboundedSender<ThreadEvent>,
}

impl Routes {
    fn listener(&self, thread_id: &str) -> Option<&Listener> {
        self.listeners.get(thread_id).or_else(|| {
            self.workers
                .get(thread_id)
                .and_then(|served| self.listeners.get(served))
        })
    }

    /// Stop a listener's listening, and forget the turns and threads only it
    /// heard. A listener that has been replaced leaves its successor in
    /// place.
    fn remove(&mut self, thread_id: &str, id: u64) {
        if self
            .listeners
            .get(thread_id)
            .is_none_or(|listener| listener.id != id)
        {
            return;
        }
        self.listeners.remove(thread_id);
        self.turns.retain(|_, thread| thread != thread_id);
        self.workers.retain(|_, served| served != thread_id);
    }

    /// Note a turn that has started: on a listened-to thread, or on a thread
    /// working for a turn of one.
    fn note_turn(&mut self, params: &Value) {
        let text = |path: &str| params.pointer(path).and_then(Value::as_str);
        let (Some(thread), Some(turn)) = (text("/threadId"), text("/turn/id")) else {
            return;
        };
        if let Some(tell) = self.begun.get(thread)
            && tell.send(turn.to_owned()).is_err()
        {
            self.begun.remove(thread);
        }
        if self.listeners.contains_key(thread) {
            self.turns.insert(turn.to_owned(), thread.to_owned());
        } else if let Some(served) = text("/turn/rootTurnId").and_then(|root| self.turns.get(root))
        {
            self.workers.insert(thread.to_owned(), served.clone());
        }
    }

    /// Hand `event` to the listener of the thread it names, giving it back
    /// where nobody is listening.
    fn deliver(&mut self, event: ThreadEvent) -> Result<(), ThreadEvent> {
        if let ThreadEvent::Notification(notification) = &event {
            let params = &notification.params;
            let method = notification.method.as_str();
            if let "turn/started" | "turn/completed" = method
                && let Some(turn) = params.pointer("/turn/id").and_then(Value::as_str)
            {
                self.announced.insert(turn.to_owned());
            }
            match method {
                "turn/started" => self.note_turn(params),
                "account/login/completed" => match params["loginId"].as_str() {
                    Some(id) => drop(self.sign_ins.remove(id)),
                    None => self.sign_ins.clear(),
                },
                _ => {}
            }
        }
        let params = match &event {
            ThreadEvent::Notification(notification) => &notification.params,
            ThreadEvent::Request(request) => &request.params,
            ThreadEvent::StopAsked => return Err(event),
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

/// One listener's events for a thread and the threads working for its turns.
/// Dropping it stops the listening: a request nobody has read is refused, and
/// a notification is discarded.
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

    /// An event that has arrived and not been read, without waiting for one.
    pub fn unread(&mut self) -> Option<ThreadEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for ThreadEvents {
    fn drop(&mut self) {
        lock(&self.client.routes).remove(&self.thread_id, self.id);
        // Nothing more can arrive, so these are the requests that came too
        // late to be read.
        while let Some(event) = self.unread() {
            if let ThreadEvent::Request(request) = event {
                self.client.refuse_stray(request);
            }
        }
    }
}

type Waiting = HashMap<u64, oneshot::Sender<Result<Value, ClientError>>>;
type Pending = Arc<std::sync::Mutex<Waiting>>;

fn waiting(pending: &Pending) -> std::sync::MutexGuard<'_, Waiting> {
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What became of a request on its way to the server. The first to say
/// decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// It is being written, so the server may act on it.
    Sent,
    Withdrawn,
}

/// One frame on its way to the server, and what became of it where it can be
/// withdrawn.
struct Frame {
    bytes: Vec<u8>,
    fate: Option<Arc<OnceLock<Fate>>>,
}

impl Frame {
    /// Whether it is to be written, which from here on it is.
    fn goes(&self) -> bool {
        self.fate
            .as_ref()
            .is_none_or(|fate| *fate.get_or_init(|| Fate::Sent) == Fate::Sent)
    }
}

/// A request that has been asked, and its answer still to come.
pub struct Asked {
    id: u64,
    answer: oneshot::Receiver<Result<Value, ClientError>>,
    fate: Arc<OnceLock<Fate>>,
    client: AppServerClient,
}

impl Asked {
    /// What takes the request back while it has yet to be sent.
    pub fn withdrawal(&self) -> Withdrawal {
        Withdrawal {
            id: self.id,
            fate: Arc::clone(&self.fate),
            pending: Arc::clone(&self.client.pending),
        }
    }

    /// The answer, waited for as long as the server runs.
    pub async fn answered(self) -> Result<Value, ClientError> {
        tokio::select! {
            biased;
            answered = self.answer => answered.unwrap_or(Err(ClientError::Closed)),
            () = self.client.closed.cancelled() => {
                waiting(&self.client.pending).remove(&self.id);
                Err(ClientError::Closed)
            }
        }
    }
}

/// Takes one request back, for as long as the server has not been sent it: a
/// server that is slow to read leaves what it is asked waiting here.
#[derive(Clone)]
pub struct Withdrawal {
    id: u64,
    fate: Arc<OnceLock<Fate>>,
    pending: Pending,
}

impl Withdrawal {
    /// Whether the server is never sent the request. It is then answered with
    /// [`ClientError::Withdrawn`].
    pub fn withdraw(&self) -> bool {
        let withdrawn = *self.fate.get_or_init(|| Fate::Withdrawn) == Fate::Withdrawn;
        if withdrawn && let Some(answer) = waiting(&self.pending).remove(&self.id) {
            let _ = answer.send(Err(ClientError::Withdrawn));
        }
        withdrawn
    }
}

/// Multiplexed line-delimited JSON-RPC client.
#[derive(Clone)]
pub struct AppServerClient {
    /// Frames on their way to the server. One task writes them, so a caller
    /// that is stopped never leaves half a frame behind, and none waits on a
    /// server that has stopped reading.
    outgoing: mpsc::UnboundedSender<Frame>,
    pending: Pending,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    routes: SharedRoutes,
    closed: CancellationToken,
    timeout: Duration,
}

fn spawn_writer<W>(mut stdin: W) -> mpsc::UnboundedSender<Frame>
where
    W: AsyncWrite + Send + Unpin + 'static,
{
    let (outgoing, mut frames) = mpsc::unbounded_channel::<Frame>();
    tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            if !frame.goes() {
                continue;
            }
            let written = async {
                stdin.write_all(&frame.bytes).await?;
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
            pending: Pending::default(),
            next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            routes: SharedRoutes::default(),
            closed,
            timeout,
        };
        client.spawn_reader(stdout);
        client
    }

    /// Listen to one thread and the threads working for its turns. The latest
    /// listener for a thread replaces an earlier one.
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

    /// Whether the server is needed for something under way: a thread is
    /// being listened to, as one is for as long as a turn runs on it, or the
    /// person is signing in.
    pub fn is_in_use(&self) -> bool {
        let mut routes = lock(&self.routes);
        routes
            .sign_ins
            .retain(|_, began| began.elapsed() < SIGN_IN_LIMIT);
        !routes.listeners.is_empty() || !routes.sign_ins.is_empty()
    }

    /// Remember that the server began the sign-in `id`, until it says that it
    /// is over.
    pub fn note_sign_in(&self, id: &str) {
        lock(&self.routes)
            .sign_ins
            .insert(id.to_owned(), Instant::now());
    }

    /// Remember that `thread_id` was started over this connection, with what
    /// only a start can ask for, and what the server `answered` to that.
    pub fn note_started(&self, thread_id: &str, answered: Value) {
        lock(&self.routes)
            .started
            .insert(thread_id.to_owned(), answered);
    }

    /// Whether `thread_id` was started over this connection, so by the app
    /// server that is still running.
    pub fn has_started(&self, thread_id: &str) -> bool {
        lock(&self.routes).started.contains_key(thread_id)
    }

    /// What the server answered as it started `thread_id` over this
    /// connection.
    pub fn started_with(&self, thread_id: &str) -> Option<Value> {
        lock(&self.routes).started.get(thread_id).cloned()
    }

    /// Whether the server has said that the turn `turn_id` began. It answers
    /// a request for one before it has, and cannot stop it until then.
    pub fn has_announced(&self, turn_id: &str) -> bool {
        lock(&self.routes).announced.contains(turn_id)
    }

    /// The id of each turn the server says has begun on `thread_id` from now
    /// on, whoever listens to the thread. The latest to ask is told.
    pub fn turns_begun_on(&self, thread_id: &str) -> mpsc::UnboundedReceiver<String> {
        let (tell, begun) = mpsc::unbounded_channel();
        let mut routes = lock(&self.routes);
        if !routes.closed {
            routes.begun.insert(thread_id.to_owned(), tell);
        }
        begun
    }

    /// Tell whoever listens to `thread_id`, among what the server sends, that
    /// it is now being asked to stop what goes on there.
    pub fn mark_stop(&self, thread_id: &str) {
        if let Some(listener) = lock(&self.routes).listener(thread_id) {
            // One that has gone wants to know nothing more.
            let _ = listener.events.send(ThreadEvent::StopAsked);
        }
    }

    pub async fn closed(&self) {
        self.closed.cancelled().await;
    }

    /// How long the server is given to answer a request.
    pub fn time_limit(&self) -> Duration {
        self.timeout
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let asked = self.ask(method, params)?;
        let id = asked.id;
        tokio::select! {
            biased;
            answered = asked.answered() => answered,
            () = tokio::time::sleep(self.timeout) => {
                waiting(&self.pending).remove(&id);
                Err(ClientError::Timeout {
                    method: method.to_string(),
                })
            }
        }
    }

    /// [`Self::request`], waiting for the answer for as long as the server
    /// runs: for a request whose late answer still says something has begun.
    pub async fn request_until_answered(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, ClientError> {
        self.ask(method, params)?.answered().await
    }

    /// Ask the server something, at once: what is asked next comes after it.
    pub fn ask(&self, method: &str, params: Value) -> Result<Asked, ClientError> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, answer) = oneshot::channel();
        waiting(&self.pending).insert(id, tx);
        let fate = Arc::new(OnceLock::new());
        let frame = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        if let Err(error) = self.queue(&frame, Some(Arc::clone(&fate))) {
            waiting(&self.pending).remove(&id);
            return Err(error);
        }
        Ok(Asked {
            id,
            answer,
            fate,
            client: self.clone(),
        })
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

    /// Refuse a request made for no turn that is being listened to: the
    /// server waits for an answer to every request it makes.
    pub fn refuse_stray(&self, request: ServerRequest) {
        tracing::warn!(method = %request.method, "refusing an app-server request made for no running turn");
        let _ = self.respond_error(
            request.id,
            -32601,
            "the turn this was asked for is not running",
        );
    }

    fn send(&self, value: &Value) -> Result<(), ClientError> {
        self.queue(value, None)
    }

    fn queue(&self, value: &Value, fate: Option<Arc<OnceLock<Fate>>>) -> Result<(), ClientError> {
        let mut bytes =
            serde_json::to_vec(value).map_err(|error| ClientError::Malformed(error.to_string()))?;
        bytes.push(b'\n');
        self.outgoing
            .send(Frame { bytes, fate })
            .map_err(|_| ClientError::Closed)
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
                    // It may hold a key: nothing says what was printed.
                    tracing::warn!(length = line.len(), "ignoring malformed app-server frame");
                    continue;
                };
                if let Some(id) = frame.get("id").and_then(Value::as_u64)
                    && (frame.get("result").is_some() || frame.get("error").is_some())
                {
                    let asked = waiting(&pending).remove(&id);
                    if let Some(tx) = asked {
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
                    client.refuse_stray(request);
                }
            }
            {
                let mut routes = lock(&routes);
                routes.closed = true;
                routes.listeners.clear();
                routes.begun.clear();
            }
            for (_, tx) in waiting(&pending).drain() {
                let _ = tx.send(Err(ClientError::Closed));
            }
            closed.cancel();
        });
    }
}
