//! Which of Codex's turns are doing this turn's work.
//!
//! A thread outlives a turn, and so can what Codex left going on it. An
//! agent Codex starts works on a thread of its own, on turns that name the
//! one they are for. A request is served only where it was made by a turn of
//! this account, and what is still going when the turn ends is stopped with
//! it.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Value, json};
use swage_codex::{AppServerClient, ServerEvent};

/// The Codex turns that have worked for one turn, by their id.
#[derive(Default)]
pub(super) struct CodexTurns {
    turns: HashMap<String, CodexTurn>,
    client: Option<AppServerClient>,
}

struct CodexTurn {
    thread_id: String,
    running: bool,
}

/// The turn `params` is about.
fn turn_id(params: &Value) -> Option<&str> {
    params
        .get("turnId")
        .or_else(|| params.pointer("/turn/id"))?
        .as_str()
}

impl CodexTurns {
    /// Codex has started a turn at this turn's asking.
    pub(super) fn started(&mut self, client: &AppServerClient, thread_id: &str, turn_id: &str) {
        self.client = Some(client.clone());
        self.add(thread_id, turn_id);
    }

    fn add(&mut self, thread_id: &str, turn_id: &str) {
        self.turns
            .entry(turn_id.to_owned())
            .or_insert_with(|| CodexTurn {
                thread_id: thread_id.to_owned(),
                running: true,
            });
    }

    /// Note a turn started on behalf of one of these, and one that has
    /// ended.
    pub(super) fn note(&mut self, notification: &ServerEvent) {
        let params = &notification.params;
        match notification.method.as_str() {
            "turn/started" => {
                if let Some(thread_id) = params["threadId"].as_str()
                    && let Some(turn_id) = turn_id(params)
                    && let Some(root) = params.pointer("/turn/rootTurnId").and_then(Value::as_str)
                    && self.turns.contains_key(root)
                {
                    self.add(thread_id, turn_id);
                }
            }
            "turn/completed" => {
                if let Some(turn) = turn_id(params).and_then(|id| self.turns.get_mut(id)) {
                    turn.running = false;
                }
            }
            _ => {}
        }
    }

    /// Whether `params` is about one of these turns, on its own thread.
    pub(super) fn include(&self, params: &Value) -> bool {
        turn_id(params)
            .and_then(|id| self.turns.get(id))
            .is_some_and(|turn| params["threadId"] == turn.thread_id.as_str())
    }

    /// Stop what is still going: every turn that has not ended, then every
    /// command left running on their threads, which an interrupted turn
    /// leaves behind it. Codex is asked for all of a kind at once, so one it
    /// is slow to answer for holds up no other.
    pub(super) async fn stop(&mut self) {
        let Some(client) = &self.client else {
            return;
        };
        let running = self.turns.iter_mut().filter(|(_, turn)| turn.running);
        let interrupts: Vec<_> = running
            .map(|(id, turn)| {
                turn.running = false;
                json!({"threadId": turn.thread_id, "turnId": id})
            })
            .map(|params| ("turn/interrupt", params))
            .collect();
        let threads: BTreeSet<_> = self.turns.values().map(|turn| &turn.thread_id).collect();
        let commands = threads
            .into_iter()
            .map(|thread_id| json!({ "threadId": thread_id }))
            .map(|params| ("thread/backgroundTerminals/clean", params));
        let ask = async |(method, params)| {
            if let Err(error) = client.request(method, params).await {
                tracing::debug!(%error, method, "Codex could not be asked to stop its work");
            }
        };
        futures::future::join_all(interrupts.into_iter().map(&ask)).await;
        futures::future::join_all(commands.map(&ask)).await;
    }
}
