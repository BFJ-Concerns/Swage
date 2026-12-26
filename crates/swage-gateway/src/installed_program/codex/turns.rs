//! Which of Codex's turns are doing this turn's work.
//!
//! A thread outlives a turn, and so can what Codex left going on it. An
//! agent Codex starts works on a thread of its own, on turns that name the
//! one they are for. A request is served only where it was made by a turn of
//! this account, and what is still going when the turn ends is stopped with
//! it.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use serde_json::{Value, json};
use swage_codex::{AppServerClient, ClientError, ServerEvent};

/// How often Codex is asked to stop one thing before that is given up.
const STOP_ATTEMPTS: u32 = 4;

/// How long the first refusal is waited on before asking again. Each later
/// one is waited on for as long again as the one before it.
const STOP_WAIT: Duration = Duration::from_millis(100);

/// The Codex turns that have worked for one turn. Each copy is of the same
/// account.
#[derive(Clone, Default)]
pub(super) struct CodexTurns {
    account: Arc<Mutex<Account>>,
    /// Held while Codex is asked to stop, so that it is asked once for each.
    stopping: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct Account {
    /// By their id.
    turns: HashMap<String, CodexTurn>,
    client: Option<AppServerClient>,
    /// The turn Codex has been asked to start and has not answered for.
    starting: Option<Starting>,
    /// Whether a stop has given up waiting for that answer.
    given_up: bool,
    /// The threads whose commands Codex says it has stopped since a turn last
    /// began on them, and those whose commands it would not.
    cleared: BTreeSet<String>,
    not_cleared: BTreeSet<String>,
}

struct CodexTurn {
    thread_id: String,
    stands: Stands,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stands {
    Running,
    /// Codex was asked to stop it and would not.
    NotStopped,
    Over,
}

/// The id of a turn Codex was asked to start, or why there is none.
pub(super) type Starting = Shared<BoxFuture<'static, Result<String, NotStarted>>>;

/// Why Codex named no turn it had started, in words that can follow "Codex
/// did not finish the turn".
#[derive(Clone, Debug)]
pub(super) enum NotStarted {
    /// It would not start one.
    Refused(String),
    /// It may have started one all the same.
    Unsure(String),
}

/// What Codex has not stopped of the work it was asked to stop.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct GoesOn {
    pub(super) turns: Vec<String>,
    /// The threads whose commands it would not stop.
    pub(super) commands_on: Vec<String>,
    /// Whether it has yet to say if it started a turn it was asked for.
    pub(super) may_have_started: bool,
}

impl GoesOn {
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The turn `params` is about.
fn turn_id(params: &Value) -> Option<&str> {
    params
        .get("turnId")
        .or_else(|| params.pointer("/turn/id"))?
        .as_str()
}

/// `error` in words that can follow "Codex did not finish the turn".
pub(super) fn why(error: ClientError) -> String {
    match error {
        ClientError::Rpc { message, .. } => message,
        ClientError::Closed => "it stopped before finishing".to_owned(),
        error => error.to_string(),
    }
}

impl Account {
    fn add(&mut self, thread_id: &str, turn_id: &str) {
        self.turns
            .entry(turn_id.to_owned())
            .or_insert_with(|| CodexTurn {
                thread_id: thread_id.to_owned(),
                stands: Stands::Running,
            });
        self.cleared.remove(thread_id);
        self.not_cleared.remove(thread_id);
    }

    fn goes_on(&self) -> GoesOn {
        let mut turns: Vec<_> = self
            .turns
            .iter()
            .filter(|(_, turn)| turn.stands != Stands::Over)
            .map(|(id, _)| id.clone())
            .collect();
        turns.sort_unstable();
        GoesOn {
            turns,
            commands_on: self.not_cleared.iter().cloned().collect(),
            may_have_started: self.starting.is_some(),
        }
    }
}

impl CodexTurns {
    fn account(&self) -> MutexGuard<'_, Account> {
        self.account
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Ask Codex to start a turn on `thread_id`, and give its id. A turn
    /// Codex starts is on the account however late it says so, whether or not
    /// anyone still waits for it, so one started as the person stopped is
    /// stopped too.
    pub(super) fn start(
        &self,
        client: &AppServerClient,
        thread_id: &str,
        params: Value,
    ) -> Starting {
        let (turns, client, thread_id) = (self.clone(), client.clone(), thread_id.to_owned());
        let mut account = self.account();
        account.client = Some(client.clone());
        let starting = async move {
            let answer = client.request_until_answered("turn/start", params).await;
            let started = match answer {
                Ok(started) => started
                    .pointer("/turn/id")
                    .or_else(|| started.get("turnId"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| NotStarted::Unsure("it named no turn".to_owned())),
                Err(error @ ClientError::Rpc { .. }) => Err(NotStarted::Refused(why(error))),
                Err(error) => Err(NotStarted::Unsure(why(error))),
            };
            let given_up = {
                let mut account = turns.account();
                account.starting = None;
                if let Ok(id) = &started {
                    account.add(&thread_id, id);
                }
                std::mem::take(&mut account.given_up)
            };
            // Nobody else is left to stop it.
            if given_up && started.is_ok() {
                tokio::spawn(async move { turns.stop().await });
            }
            started
        }
        .boxed()
        .shared();
        account.starting = Some(starting.clone());
        tokio::spawn(starting.clone());
        starting
    }

    /// Note a turn started on behalf of one of these, and one that has
    /// ended.
    pub(super) fn note(&self, notification: &ServerEvent) {
        let params = &notification.params;
        let mut account = self.account();
        match notification.method.as_str() {
            "turn/started" => {
                if let Some(thread_id) = params["threadId"].as_str()
                    && let Some(turn_id) = turn_id(params)
                    && let Some(root) = params.pointer("/turn/rootTurnId").and_then(Value::as_str)
                    && account.turns.contains_key(root)
                {
                    account.add(thread_id, turn_id);
                }
            }
            "turn/completed" => {
                if let Some(turn) = turn_id(params).and_then(|id| account.turns.get_mut(id)) {
                    turn.stands = Stands::Over;
                }
            }
            _ => {}
        }
    }

    /// Whether `params` is about one of these turns, on its own thread.
    pub(super) fn include(&self, params: &Value) -> bool {
        let account = self.account();
        turn_id(params)
            .and_then(|id| account.turns.get(id))
            .is_some_and(|turn| params["threadId"] == turn.thread_id.as_str())
    }

    /// Whether any of these turns has neither ended nor been asked to stop.
    pub(super) fn any_running(&self) -> bool {
        let account = self.account();
        account
            .turns
            .values()
            .any(|turn| turn.stands == Stands::Running)
    }

    /// Whether Codex has said that nothing of these turns goes on on
    /// `thread_id`, their commands included.
    pub(super) fn are_stopped_on(&self, thread_id: &str) -> bool {
        let account = self.account();
        account.cleared.contains(thread_id)
            && account
                .turns
                .values()
                .all(|turn| turn.thread_id != thread_id || turn.stands == Stands::Over)
    }

    /// Stop what is still going: every turn that has not ended, then every
    /// command left running on their threads, which an interrupted turn
    /// leaves behind it. Codex is asked for all of a kind at once, so one it
    /// is slow to answer for holds up no other. What it has answered for
    /// already it is not asked again. Dropped before it is done, it leaves
    /// the rest to the next. Gives what goes on all the same.
    pub(super) async fn stop(&self) -> GoesOn {
        let _one_at_a_time = self.stopping.lock().await;
        let client = self.account().client.clone();
        let Some(client) = &client else {
            return GoesOn::default();
        };
        let starting = {
            let account = self.account();
            account.starting.clone().filter(|_| !account.given_up)
        };
        if let Some(starting) = starting
            && tokio::time::timeout(client.time_limit(), starting)
                .await
                .is_err()
        {
            let mut account = self.account();
            // One that has answered since is seen to below.
            account.given_up = account.starting.is_some();
        }
        let running: Vec<_> = self
            .account()
            .turns
            .iter()
            .filter(|(_, turn)| turn.stands == Stands::Running)
            .map(|(id, turn)| (id.clone(), turn.thread_id.clone()))
            .collect();
        let asked = running.into_iter().map(|(id, thread_id)| async move {
            let params = json!({ "threadId": thread_id, "turnId": id });
            let stopped = match ask_to_stop(client, "turn/interrupt", params).await {
                Ok(()) | Err(ClientError::Closed) => true,
                Err(ClientError::Rpc { message, .. }) => is_over(&message),
                Err(_) => false,
            };
            // It may have ended by itself meanwhile.
            if let Some(turn) = self.account().turns.get_mut(&id)
                && turn.stands == Stands::Running
            {
                turn.stands = if stopped {
                    Stands::Over
                } else {
                    Stands::NotStopped
                };
            }
        });
        futures::future::join_all(asked).await;
        let threads: BTreeSet<_> = {
            let account = self.account();
            let of_these = account.turns.values().map(|turn| &turn.thread_id);
            of_these
                .filter(|thread| {
                    !account.cleared.contains(*thread) && !account.not_cleared.contains(*thread)
                })
                .cloned()
                .collect()
        };
        let asked = threads.into_iter().map(|thread_id| async move {
            let params = json!({ "threadId": thread_id });
            match ask_to_stop(client, "thread/backgroundTerminals/clean", params).await {
                Ok(()) => self.account().cleared.insert(thread_id),
                // What it left running is not known, and nobody is left to
                // ask.
                Err(ClientError::Closed) => false,
                Err(_) => self.account().not_cleared.insert(thread_id),
            }
        });
        futures::future::join_all(asked).await;
        self.account().goes_on()
    }

    /// Has Codex stop these turns once what this gives is dropped, unless
    /// that is told the work ended by itself.
    pub(super) fn stopped_if_dropped(&self) -> StopsIfDropped {
        StopsIfDropped(Some(self.clone()))
    }
}

/// Has Codex stop the turns it holds, once dropped: at once, and with nobody
/// waiting on Codex's answer.
pub(super) struct StopsIfDropped(Option<CodexTurns>);

impl StopsIfDropped {
    pub(super) fn ended_by_itself(mut self) {
        self.0 = None;
    }
}

impl Drop for StopsIfDropped {
    fn drop(&mut self) {
        if let Some(turns) = self.0.take() {
            tokio::spawn(async move { turns.stop().await });
        }
    }
}

/// Whether a refusal to stop a turn says that there is none to stop.
fn is_over(refusal: &str) -> bool {
    refusal.to_ascii_lowercase().contains("no active turn")
}

/// Ask Codex to stop something, again where it refuses: a turn it has only
/// just begun is one it may not yet stop.
async fn ask_to_stop(
    client: &AppServerClient,
    method: &str,
    params: Value,
) -> Result<(), ClientError> {
    let mut attempt = 1;
    loop {
        let error = match client.request(method, params.clone()).await {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        // One that does not answer is not asked over and over while the
        // person waits.
        let ask_again = attempt < STOP_ATTEMPTS
            && matches!(&error, ClientError::Rpc { message, .. } if !is_over(message));
        if !ask_again {
            return Err(error);
        }
        tracing::warn!(%error, method, attempt, "Codex did not stop what it was asked to");
        tokio::time::sleep(STOP_WAIT * attempt).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// Codex's end of the transport.
    struct Codex {
        asked: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    }

    impl Codex {
        /// The next request, waited for as long as one can be owed.
        async fn asked(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.asked.next_line())
                .await
                .expect("Codex is asked for something more");
            serde_json::from_str(&line.unwrap().unwrap()).unwrap()
        }

        async fn answer(&mut self, request: &Value, with: Value) {
            let mut answer = with;
            answer["jsonrpc"] = "2.0".into();
            answer["id"] = request["id"].clone();
            let line = format!("{answer}\n");
            self.write.write_all(line.as_bytes()).await.unwrap();
        }

        /// Take the request to stop `turn_id` and its thread's commands.
        async fn stops(&mut self, turn_id: &str) {
            let interrupt = self.asked().await;
            assert_eq!(interrupt["method"], "turn/interrupt");
            assert_eq!(interrupt["params"]["turnId"], turn_id);
            self.answer(&interrupt, json!({"result":{}})).await;
            let clean = self.asked().await;
            assert_eq!(clean["method"], "thread/backgroundTerminals/clean");
            self.answer(&clean, json!({"result":{}})).await;
        }
    }

    /// A Codex that has been asked to start a turn and has not answered, by
    /// a turn that no longer waits for it. A request is waited on for `limit`.
    async fn asked_to_start(limit: Duration) -> (CodexTurns, Codex, Value) {
        let (ours, codex) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(ours);
        let client = AppServerClient::new(write, read, limit);
        let (read, write) = tokio::io::split(codex);
        let mut codex = Codex {
            asked: BufReader::new(read).lines(),
            write,
        };
        let turns = CodexTurns::default();
        drop(turns.start(&client, "thread", json!({})));
        let start = codex.asked().await;
        assert_eq!(start["method"], "turn/start");
        (turns, codex, start)
    }

    fn started() -> Value {
        json!({"result":{"turn":{"id":"late"}}})
    }

    /// A Stop while Codex is still being asked to start a turn waits for its
    /// answer and stops the turn it names, which would otherwise go on with
    /// nobody listening.
    #[tokio::test]
    async fn a_turn_codex_starts_as_the_person_stops_is_stopped() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(5)).await;
        let stopping = tokio::spawn(async move { turns.stop().await });
        codex.answer(&start, started()).await;
        codex.stops("late").await;
        assert!(stopping.await.unwrap().is_empty());
    }

    /// A stop that is dropped while it waits, as one for access taken away
    /// is by the person's own Stop, leaves what it had not stopped to the
    /// next.
    #[tokio::test]
    async fn what_a_dropped_stop_was_waiting_for_the_next_one_stops() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(5)).await;
        let dropped = tokio::time::timeout(Duration::from_millis(100), turns.stop()).await;
        assert!(dropped.is_err(), "Codex has not said what it started");
        let stopping = tokio::spawn(async move { turns.stop().await });
        tokio::task::yield_now().await;
        codex.answer(&start, started()).await;
        codex.stops("late").await;
        assert!(stopping.await.unwrap().is_empty());
    }

    /// Nobody waits for ever for Codex to say whether it has begun, and what
    /// it says it began after that is stopped as it says so.
    #[tokio::test]
    async fn a_turn_codex_says_it_started_once_the_stop_has_given_up_is_stopped() {
        let (turns, mut codex, start) = asked_to_start(Duration::from_secs(1)).await;
        assert!(!turns.stop().await.is_empty(), "it may still be at work");
        codex.answer(&start, started()).await;
        codex.stops("late").await;
    }
}
