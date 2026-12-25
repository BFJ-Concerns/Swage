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

/// How often Codex is asked to stop one turn before that is given up.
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
    /// The turn Codex has been asked to start and may not have answered for.
    starting: Option<Starting>,
    /// The threads whose commands have been stopped since a turn last began
    /// on them.
    cleared: BTreeSet<String>,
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

/// The id of a turn Codex was asked to start, or why it did not start it.
pub(super) type Starting = Shared<BoxFuture<'static, Result<String, String>>>;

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
    }
}

impl CodexTurns {
    fn account(&self) -> MutexGuard<'_, Account> {
        self.account
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Ask Codex to start a turn on `thread_id`, and give its id. A turn
    /// Codex starts is on the account whether or not anyone still waits for
    /// it, so one started as the person stopped is stopped too.
    pub(super) fn start(
        &self,
        client: &AppServerClient,
        thread_id: &str,
        params: Value,
    ) -> Starting {
        let (turns, client, thread_id) = (self.clone(), client.clone(), thread_id.to_owned());
        self.account().client = Some(client.clone());
        let starting = async move {
            let started = client.request("turn/start", params).await.map_err(why)?;
            let id = started
                .pointer("/turn/id")
                .or_else(|| started.get("turnId"))
                .and_then(Value::as_str)
                .ok_or_else(|| "it named no turn".to_owned())?;
            turns.account().add(&thread_id, id);
            Ok::<_, String>(id.to_owned())
        }
        .boxed()
        .shared();
        self.account().starting = Some(starting.clone());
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

    /// Stop what is still going: every turn that has not ended, then every
    /// command left running on their threads, which an interrupted turn
    /// leaves behind it. Codex is asked for all of a kind at once, so one it
    /// is slow to answer for holds up no other. What it has been asked to
    /// stop already it is not asked again. Gives the turns it would not stop.
    pub(super) async fn stop(&self) -> Vec<String> {
        let _one_at_a_time = self.stopping.lock().await;
        let starting = self.account().starting.take();
        if let Some(starting) = starting {
            let _ = starting.await;
        }
        let (client, running) = {
            let account = self.account();
            let Some(client) = account.client.clone() else {
                return Vec::new();
            };
            let running: Vec<_> = account
                .turns
                .iter()
                .filter(|(_, turn)| turn.stands == Stands::Running)
                .map(|(id, turn)| (id.clone(), turn.thread_id.clone()))
                .collect();
            (client, running)
        };
        let client = &client;
        let asked = running.into_iter().map(|(id, thread_id)| async move {
            let stopped = interrupt(client, &thread_id, &id).await;
            (id, stopped)
        });
        for (id, stopped) in futures::future::join_all(asked).await {
            let mut account = self.account();
            // It may have ended by itself meanwhile.
            if let Some(turn) = account.turns.get_mut(&id)
                && turn.stands == Stands::Running
            {
                turn.stands = if stopped {
                    Stands::Over
                } else {
                    Stands::NotStopped
                };
            }
        }
        let threads: Vec<_> = {
            let mut account = self.account();
            let of_these: BTreeSet<_> = account
                .turns
                .values()
                .map(|turn| turn.thread_id.clone())
                .collect();
            of_these
                .into_iter()
                .filter(|thread| account.cleared.insert(thread.clone()))
                .collect()
        };
        futures::future::join_all(threads.into_iter().map(|thread_id| async move {
            let params = json!({ "threadId": thread_id });
            let cleaned = client
                .request("thread/backgroundTerminals/clean", params)
                .await;
            if let Err(error) = cleaned {
                tracing::debug!(%error, "Codex could not be asked to stop its commands");
            }
        }))
        .await;
        self.account()
            .turns
            .iter()
            .filter(|(_, turn)| turn.stands == Stands::NotStopped)
            .map(|(id, _)| id.clone())
            .collect()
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

/// Have Codex stop one of its turns, asking again where it refuses: a turn
/// it has only just begun is one it may not yet stop. Whether the turn goes
/// on no more.
async fn interrupt(client: &AppServerClient, thread_id: &str, turn_id: &str) -> bool {
    for attempt in 1..=STOP_ATTEMPTS {
        let params = json!({ "threadId": thread_id, "turnId": turn_id });
        match client.request("turn/interrupt", params).await {
            Ok(_) | Err(ClientError::Closed) => return true,
            Err(ClientError::Rpc { message, .. })
                if message.to_ascii_lowercase().contains("no active turn") =>
            {
                return true;
            }
            Err(error) => {
                tracing::warn!(%error, attempt, "Codex did not stop a turn it was asked to");
                // One that does not answer is not asked over and over while
                // the person waits.
                if matches!(error, ClientError::Timeout { .. }) {
                    return false;
                }
            }
        }
        if attempt < STOP_ATTEMPTS {
            tokio::time::sleep(STOP_WAIT * attempt).await;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// A Stop while Codex is still being asked to start a turn waits for its
    /// answer and stops the turn it names, which would otherwise go on with
    /// nobody listening.
    #[tokio::test]
    async fn a_turn_codex_starts_as_the_person_stops_is_stopped() {
        let (ours, codex) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(ours);
        let client = AppServerClient::new(write, read, Duration::from_secs(5));
        let (read, mut write) = tokio::io::split(codex);
        let mut asked = BufReader::new(read).lines();

        let turns = CodexTurns::default();
        let starting = turns.start(&client, "thread", json!({}));
        let start: Value =
            serde_json::from_str(&asked.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(start["method"], "turn/start");
        // The turn that asked for it is stopped, and no longer waits for it.
        drop(starting);
        let stopping = tokio::spawn({
            let turns = turns.clone();
            async move { turns.stop().await }
        });
        let answer = json!({"jsonrpc":"2.0","id":start["id"],"result":{"turn":{"id":"late"}}});
        write
            .write_all(format!("{answer}\n").as_bytes())
            .await
            .unwrap();
        let mut stopped = Vec::new();
        for _ in 0..2 {
            let request: Value =
                serde_json::from_str(&asked.next_line().await.unwrap().unwrap()).unwrap();
            let answer = json!({"jsonrpc":"2.0","id":request["id"],"result":{}});
            write
                .write_all(format!("{answer}\n").as_bytes())
                .await
                .unwrap();
            stopped.push((
                request["method"].clone(),
                request["params"]["turnId"].clone(),
            ));
        }
        assert_eq!(stopped[0], (json!("turn/interrupt"), json!("late")));
        assert_eq!(stopped[1].0, "thread/backgroundTerminals/clean");
        assert!(stopping.await.unwrap().is_empty());
    }
}
