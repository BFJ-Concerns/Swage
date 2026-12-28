//! Which of Codex's turns are doing this turn's work.
//!
//! A thread outlives a turn, and so can what Codex left going on it. An
//! agent Codex starts works on a thread of its own, on turns that name the
//! one they are for. A request is served only where it was made by a turn of
//! this account, and what is still going when the turn ends is stopped with
//! it. What Codex reports of their model calls is the turn's to pay for,
//! whichever of them made it.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Value, json};
use swage_codex::{AppServerClient, ServerEvent};

/// The Codex turns that have worked for one turn, by their id.
#[derive(Default)]
pub(super) struct CodexTurns {
    turns: HashMap<String, CodexTurn>,
    /// The model of each agent Codex named one for, by the agent's thread.
    agent_models: HashMap<String, String>,
    /// What Codex last said that each thread has taken in all, and with its
    /// last call.
    counts: HashMap<String, (Value, Value)>,
    client: Option<AppServerClient>,
    /// Codex has been asked to stop them.
    stopping: bool,
}

struct CodexTurn {
    thread_id: String,
    /// Started by Codex, for an agent of its own.
    by_codex: bool,
    /// The model Codex last said serves this turn.
    model: Option<String>,
    /// Codex has reported what a model call of it took.
    told: bool,
    running: bool,
    /// It ended with its work done, so that no call of it was cut off.
    completed: bool,
}

/// One model call Codex tells of.
#[derive(Debug, PartialEq)]
pub(super) struct ToldCall<'a> {
    /// What it took, where Codex reported that.
    pub(super) usage: Option<&'a Value>,
    /// The model that served it, where Codex has named it.
    pub(super) model: Option<String>,
    /// Made by an agent Codex started.
    pub(super) by_agent: bool,
}

/// The turn `params` is about.
fn turn_id(params: &Value) -> Option<&str> {
    params
        .get("turnId")
        .or_else(|| params.pointer("/turn/id"))?
        .as_str()
}

impl CodexTurns {
    /// Codex has started a turn at this turn's asking, on `model`.
    pub(super) fn started(
        &mut self,
        client: &AppServerClient,
        thread_id: &str,
        turn_id: &str,
        model: Option<String>,
    ) {
        self.client = Some(client.clone());
        self.add(thread_id, turn_id, model, false);
    }

    fn add(&mut self, thread_id: &str, turn_id: &str, model: Option<String>, by_codex: bool) {
        self.turns
            .entry(turn_id.to_owned())
            .or_insert_with(|| CodexTurn {
                thread_id: thread_id.to_owned(),
                by_codex,
                model,
                told: false,
                running: true,
                completed: false,
            });
    }

    /// Note a turn started on behalf of one of these, one that has ended,
    /// and the model Codex says serves one or an agent of one.
    pub(super) fn note(&mut self, notification: &ServerEvent) {
        let params = &notification.params;
        match notification.method.as_str() {
            "turn/started" => {
                if let Some(thread_id) = params["threadId"].as_str()
                    && let Some(turn_id) = turn_id(params)
                    && let Some(root) = params.pointer("/turn/rootTurnId").and_then(Value::as_str)
                    && self.turns.contains_key(root)
                {
                    self.add(thread_id, turn_id, None, true);
                }
            }
            "turn/completed" => {
                if let Some(turn) = turn_id(params).and_then(|id| self.turns.get_mut(id)) {
                    turn.running = false;
                    turn.completed = params.pointer("/turn/status") == Some(&"completed".into());
                }
            }
            "model/rerouted" if self.include(params) => {
                if let Some(turn) = turn_id(params).and_then(|id| self.turns.get_mut(id))
                    && let Some(model) = params["toModel"].as_str()
                {
                    turn.model = Some(model.to_owned());
                }
            }
            // The model an agent was given is told on the thread that started
            // it. The one a call to start an agent asks for is no answer: the
            // agent can be given another.
            "item/started" | "item/completed" if self.include(params) => {
                let item = &params["item"];
                if item["type"] == "subAgentActivity"
                    && let Some(agent) = item["agentThreadId"].as_str()
                    && let Some(model) = item["model"].as_str()
                {
                    self.agent_models.insert(agent.to_owned(), model.to_owned());
                }
            }
            _ => {}
        }
    }

    /// Whether `notification` gives the count of a thread's last call again,
    /// which Codex does as it interrupts a turn, and under that turn's name
    /// where the call was an earlier one's. Neither that call nor the
    /// thread's total moves then. Where the total before is not known, a
    /// count given while Codex is being stopped is new only if it is of the
    /// thread's first call.
    fn recounts(&mut self, notification: &ServerEvent) -> bool {
        let params = &notification.params;
        if notification.method != "thread/tokenUsage/updated" {
            return false;
        }
        let (Some(thread_id), Some(total), Some(last)) = (
            params["threadId"].as_str(),
            params.pointer("/tokenUsage/total"),
            super::last_call(params),
        ) else {
            return false;
        };
        let count = (total.clone(), last.clone());
        match self.counts.get(thread_id) {
            Some(before) if *before == count => return true,
            Some(_) => {}
            None if self.stopping && total != last => return true,
            None => {}
        }
        self.counts.insert(thread_id.to_owned(), count);
        false
    }

    /// The model call `notification` tells of, where one of these turns made
    /// it. A turn that ended with its work done made a call, even where Codex
    /// reported none. Asked once of each notification, in order.
    pub(super) fn told_call<'a>(&mut self, notification: &'a ServerEvent) -> Option<ToldCall<'a>> {
        let params = &notification.params;
        if self.recounts(notification) || !self.include(params) {
            return None;
        }
        let turn = self.turns.get_mut(turn_id(params)?)?;
        let usage = match notification.method.as_str() {
            "thread/tokenUsage/updated" => super::last_call(params),
            "turn/completed" if turn.completed && !turn.told => None,
            _ => return None,
        };
        turn.told = true;
        let model = turn.model.as_ref();
        Some(ToldCall {
            usage,
            model: model
                .or_else(|| self.agent_models.get(&turn.thread_id))
                .cloned(),
            by_agent: turn.by_codex,
        })
    }

    /// Whether an agent Codex started was cut off, or is about to be, and so
    /// can have made a call that Codex never tells of.
    pub(super) fn agent_cut_short(&self) -> bool {
        self.turns
            .values()
            .any(|turn| turn.by_codex && !turn.completed)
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
        self.stopping = true;
        let Some(client) = &self.client else {
            return;
        };
        let ask = async |method, params| {
            let asked = client.request(method, params).await;
            if let Err(error) = &asked {
                tracing::debug!(%error, method, "Codex could not be asked to stop its work");
            }
            asked.is_ok()
        };
        let running = self.turns.iter_mut().filter(|(_, turn)| turn.running);
        futures::future::join_all(running.map(async |(id, turn)| {
            let params = json!({"threadId": turn.thread_id, "turnId": id});
            turn.running = !ask("turn/interrupt", params).await;
        }))
        .await;
        let threads: BTreeSet<_> = self.turns.values().map(|turn| &turn.thread_id).collect();
        futures::future::join_all(threads.into_iter().map(|thread_id| {
            ask(
                "thread/backgroundTerminals/clean",
                json!({ "threadId": thread_id }),
            )
        }))
        .await;
    }
}
